# Local Chromium fingerprint comparison

Run from the repository root with Python 3.11+ and Docker Desktop using Linux
containers:

```powershell
python scripts/dev-env.py --check
python scripts/compare-chromium.py
```

The default performs three fresh direct/proxied pairs for **each of HTTP/1.1,
HTTP/2 and HTTP/3**. It builds the production proxy transports and local TLS/QUIC
origins, launches isolated headless Chrome profiles, and saves JSON evidence plus
an HTML comparison under `.local/chromium-comparison/<run>/`. It does not contact
ja4checker.com or any other public measurement service.

Docker image construction and Cargo dependency downloads need network access.
The measurement container runs with `--network none`: only its private loopback
is available. Container-scoped `NET_RAW` captures TCP SYN packets without host
capture software, host networking or privileged mode. Repository sources are
mounted read-only. Keys exist only in fixture memory; the exported PEM files are
public certificates. No host trust store or proxy setting changes.

For a quicker run or a parity gate:

```powershell
python scripts/compare-chromium.py --samples 1
python scripts/compare-chromium.py --protocols h2 h3 --samples 3 --require-match
```

`--output-dir PATH` selects a **new** evidence directory; existing directories are
never overwritten. `--refresh-browser` rebuilds the browser image with the
available Chrome release. Otherwise Docker may reuse its installed version.
The report records the actual browser product/version, image ID, repository
revision, tracked diff hash, fixture source hashes and effective proxy profile.
Changes during the build abort the run. Do not edit the checkout during a run.

An exit status of 0 means all requested measurements completed; differences are
reported without failing the command. `--require-match` exits 2 when normalized
differences exist. Missing evidence, protocol fallback, proxy bypass, capture or
decoding failures exit 1. A runtime failure writes `failure.json` and retains
fixture logs and completed per-leg captures; it does not produce a passing
report. The gate compares observed fields, not a compatibility allowlist.

## Chrome 159 comparison

### After the serialization changes

We ran three sets of ten fresh pairs per protocol using the same Linux Chrome
159.0.8154.58 image. The second run included the handshake callback fix and
the expanded HPACK checks. The third included per-stream trailer handling,
which the GET requests do not exercise. We rechecked all three runs' saved
HPACK blocks with the expanded checks. The Chromium profile version and
advertised capabilities stayed the same. JA4, negotiated TLS and normalized
request headers matched in all 90 pairs. TCP SYN inputs matched in all 60 TCP pairs.

| Signal | Result |
| --- | --- |
| HTTP/2 HPACK | All 30 request blocks matched byte for byte outside the fixture's varying `:authority` port. The encoder now uses Huffman coding only when it saves bytes. |
| QUIC transport parameters | Each client sent 30 distinct orders after grouping reserved IDs. Both clients sent reserved payloads ranging from 0 to 14 bytes within the intended 0–15 byte range. |
| Reserved HTTP/3 setting | Both clients sent IDs using 34–37 bits. Direct values used 19–32 bits and proxied values used 29–32 bits. Both now use a 32-bit draw for the reserved ID multiplier and a separate 32-bit value. |

The QUIC changes follow QUICHE's [transport parameter serialization](https://github.com/google/quiche/blob/main/quiche/quic/core/crypto/transport_parameters.cc)
and [HTTP/3 control stream](https://github.com/google/quiche/blob/main/quiche/quic/core/http/quic_send_control_stream.cc).
The samples show variation, with too few observations to establish identical
distributions.

The strict gate returned 2 in all three runs. In all 30 H2 pairs Transmog sent a
SETTINGS ACK before HEADERS and Chrome did not. The ACK preceded WINDOW_UPDATE
23 times and followed it seven times. All 30 H3 pairs still differed on dynamic
QPACK and datagram support. The remaining differences were variable ECH payload
lengths (20/30 H1, 21/30 H2 and 21/30 H3) and QUIC version GREASE order (13/30).

### Before the serialization changes

On December 14, 2026 we ran `python scripts/compare-chromium.py --samples 10`
on clean commit `25a1532e` with Linux Chrome 159.0.8154.58. We repeated it
with the expanded parser and `--require-match`, then rechecked the original
HPACK blocks. Both runs completed. The strict gate returned 2 for the observed
differences. The wire profile still targets Chromium 154.0.8037.99.

**No new persistent direct/proxied difference appeared** relative to the
earlier Chrome 159 development capture
(based on `3097a00a` with local changes) or Chrome 155.0.8059.79 on clean
`520e02e6`. Each baseline covered three pairs per protocol.
The browser upgrade changed the User-Agent and the brands, order and versions
in `sec-ch-ua` equally on both paths.

JA4, negotiated TLS and normalized ordered request headers and values matched
in all 60 pairs across both runs. TCP SYN inputs matched in all 40 TCP pairs.

| Fresh GET | Direct Chrome | Through Transmog |
| --- | --- | --- |
| HTTP/1.1 | GREASE ECH payload length varied | The only differing field, in 17/20 pairs |
| HTTP/2 startup | SETTINGS, WINDOW_UPDATE, HEADERS | SETTINGS ACK before HEADERS in 20/20 pairs, before WINDOW_UPDATE in 14 and after it in 6 |
| HTTP/2 HPACK | Four short values sent as plain strings | The same values Huffman-coded in 20/20 pairs, with identical encoded lengths |
| HTTP/3 QPACK | 65,536-byte dynamic table and 100 blocked streams | Both settings absent in 20/20 pairs |
| HTTP/3 datagrams | `H3_DATAGRAM=1` and QUIC `max_datagram_frame_size=65536` | Both absent in 20/20 pairs |

The earlier three-pair Chrome 159 run saw the ACK only before WINDOW_UPDATE. An older
Chrome 155 run on `ac9d6ea1` already showed both orders. The stable distinction
is the ACK before the first HEADERS. The HPACK check now distinguishes
`sec-ch-ua-mobile`, `sec-ch-ua-platform`, `upgrade-insecure-requests` and
`sec-fetch-user`. Rechecking the archived header blocks found the same four
encoding differences in both baselines.

Chrome sent 20 distinct QUIC parameter orders and reserved payloads spanning
0–15 bytes. Transmog sent one order and empty reserved payloads. Chrome's
reserved H3 setting IDs used 34–37 bits and values used 25–32 bits, compared
with 59–62 and 54–62 bits respectively through Transmog. Both baselines showed
the same pattern. These are observed ranges of decoded integers. ECH payload
length also differed in 13/20 H2 and 13/20 H3 pairs, and the position of GREASE
among available QUIC versions differed in 15/20. Both paths varied across samples.

## Measurement and coverage

Every navigation must return a unique proof token. Browser DevTools identifies
the negotiated browser protocol and certificate issuer. The origin independently
records the actual protocol, ClientHello and request; proxied cases also require
a completed production proxy exchange with the expected egress protocol. A
silent H3-to-H2 fallback fails the measurement.

For H1.1 and H2, both legs use that protocol to the origin. For H3, direct Chrome
uses QUIC; the proxied browser uses H2 CONNECT interception and Transmog uses its
production H3 origin transport. This tests **origin-facing H3 fingerprinting**;
Transmog does not provide a QUIC proxy ingress. Chrome's loopback bypass is
explicitly disabled for proxied navigations.

| Surface | Measured signals |
| --- | --- |
| JA4 / TLS | Published JA4 hash and its inputs: TLS version, SNI presence, cipher/extension counts, ALPN, sorted cipher/extension lists and ordered signature algorithms. Full public ClientHello bytes retain extension order and payloads. Decoded comparisons also include groups, key-share algorithms/lengths, TLS versions, compression, GREASE presence/positions, padding, ECH offer shape, and negotiated TLS version/cipher/ALPN. |
| JA4H inputs / HTTP | Method, HTTP version, complete ordered header names **and values**, original casing for H1.1, pseudo-header order, cookie presence/names/values, Referer and Accept-Language. A separately named SHA-256 digest covers the normalized HTTP signals. |
| JA4T inputs / TCP | Actual origin connection SYN: receive window, ordered options, MSS and window scale, plus IP TTL, option values and raw packet. Matched using both endpoints' addresses and ports. H3 explicitly reports TCP as not applicable because QUIC uses UDP. |
| H2 additional evidence | Decrypted client preface and frame bytes through the first request, ordered SETTINGS, connection WINDOW_UPDATE, frame order/flags/lengths, HEADERS priority fields, decoded header order, HPACK name and value encodings, indexing modes and indices, and dynamic table size updates. |
| H3 additional evidence | Ordered peer SETTINGS including unknown entries, decoded QPACK header order, raw/decoded QUIC transport parameters, initial datagram size/version and connection-ID lengths. |
| Attribution | Actual browser product/version, User-Agent/client hints in the request, effective proxy profile, direct/proxied certificate issuer and production egress evidence. |

These are the observable TLS, HTTP and TCP inputs behind the site's fingerprint
surfaces, with additional protocol detail. Proprietary bot-risk scores and
browser similarity estimates are not reconstructed; public-IP, ASN and
geolocation are not meaningful for loopback traffic. The report never treats
these unavailable fields as zero-risk or as evidence of parity.

The JA4 algorithm follows the [published TLS specification](https://github.com/FoxIO-LLC/ja4/blob/main/technical_details/JA4.md).
HTTP and TCP inputs are reported directly; this tool does not bundle the
separately licensed JA4H/JA4T implementations or label its own hashes as theirs.
See [upstream licensing](https://github.com/FoxIO-LLC/ja4#licensing).
Python HPACK decoding is a development-only distro package in the comparison
image. The fixture adds no shipping dependency.

## Interpretation and limits

GREASE code points, TLS random/session bytes, public key-share bytes, random
QUIC connection IDs and ephemeral listener ports are normalized where needed;
their raw values remain in the evidence. TLS extension order is retained but
excluded from stable comparison because Chromium randomizes it. Algorithm and
HTTP header order remain significant. Reserved H3 SETTINGS values are normalized
while their position and presence remain visible. The report lists fields that
varied within one client across samples; a single-pair delta in such a field is
not sufficient evidence of a systematic difference.

The HTML summary counts differing pairs per field and groups HTTP/2 startup
sequences by client. It also reports distinct QUIC parameter orders with
reserved IDs grouped, reserved parameter payload lengths and reserved H3
setting bit lengths. These distribution summaries stay outside `--require-match`.
The gate includes HPACK name and value encodings, indexing decisions and table
size updates even when the decoded text and block length match.

Chrome uses an SPKI-scoped allowance for the two ephemeral fixture CAs. Transmog
still verifies the origin using the shared production verifier and only the
fixture root. Its custom profile inherits the Chromium transport recipe, then
uses isolated OS-mode fixture trust with local-certificate overlays disabled and
the requested H1/H2/H3 protocol switches. Trust-anchor-ID metadata is the bundled
catalog, not the host's installed WebView2 component. The full effective profile
is saved in each `browser.json`. Interpret trust-anchor offer differences in
that context; this is not a comparison of Windows installed trust components.

The browser version can differ from the repository's pinned Chromium recipe;
the harness records this rather than claiming a version match. Both clients run
on the same Linux kernel, so TCP results do not qualify Windows TCP behavior.
The origin accepts a simple successful GET, declines ALPS, and uses no public
DNS. This run does not cover session resumption, real ECH DNS discovery, ALPS
server payload handling, certificate-verifier equivalence, connection reuse or
timing-based classifiers. Existing interoperability and verifier tests cover
separate aspects of those behaviors.

`results.json` and `report.html` summarize comparisons. Each leg retains
`browser.json`, `connection-*.json`, `signals.json`, `fixture.log`, public CA
certificates and (for proxied legs) `proxy-evidence.json`. `tcp-syn.json` retains
the run's local SYN observations. No TLS key log or private CA key is exported.

Parser regression checks run without Docker:

```powershell
python -m unittest discover -s scripts/tests -p test_browser_fingerprint.py -v
```

## Qualified transport defaults

HTTP/2 uses Chromium 154's 64 KiB HPACK table, 6 MiB stream receive window,
15 MiB connection receive window and 256 KiB header-list limit. Both the normal
origin client (Auto and forced H2) and the extended-CONNECT WebSocket client
apply that policy. The default 16 KiB frame size is implicit, matching Chrome's
omission of `SETTINGS_MAX_FRAME_SIZE`.

Transmog applies the HPACK size rule to both initial request headers and
trailers on the same stream. Only the initial block carries priority. A
[local TLS test](../crates/proxy-http/tests/alps.rs) checks the trailing
HEADERS frame on a POST. A second test interleaves two requests on one HTTP/2
connection and verifies that each stream keeps its own Huffman policy through
its trailers. The Chrome comparison above covers fresh GETs only.

HTTP/3 uses the same 6/15 MiB stream/connection receive credits, a 256 KiB
field-section limit, and initial peer stream credits of 100 bidirectional and
103 unidirectional streams. The latter includes three H3 control streams in
addition to Chromium's 100 application streams. Explicit embedding overrides
in `H3TransportLimits` retain their supplied values. Request pseudo-headers use
`:method`, `:authority`, `:scheme`, `:path`, followed by regular headers. QPACK
dynamic-table and datagram capabilities remain unadvertised until implemented.

The shared constants live in `network_profile::chromium_http`. The pinned
sources are Chromium 154.0.8037.99's
[`http_network_session.cc`](https://github.com/chromium/chromium/blob/154.0.8037.99/net/http/http_network_session.cc),
[`http_network_session.h`](https://github.com/chromium/chromium/blob/154.0.8037.99/net/http/http_network_session.h)
and [`quic_context.cc`](https://github.com/chromium/chromium/blob/154.0.8037.99/net/quic/quic_context.cc).
The H3 header limit is also set in
[`quic_chromium_client_session.h`](https://github.com/chromium/chromium/blob/154.0.8037.99/net/quic/quic_chromium_client_session.h).
The stream-count defaults and control-stream allowance come from Google's
QUICHE commit `80bf9559d3a4c08dde4b85abc46d190a88ffef64`, pinned by Chromium
154's DEPS: `quiche/quic/core/quic_constants.h`, `quic_config.cc`,
`quic_session.cc` and `http/quic_spdy_session.cc`.
These receive credits are finite protocol limits, independent of application
body limits and bounded request queues.

The [remaining transport plan](roadmap.md#chromium-transport-alignment) covers H2 startup ACK
ordering, H3 dynamic QPACK and datagrams, and broader comparison cases.
