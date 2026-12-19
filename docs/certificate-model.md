# Interception certificates and recorded TLS evidence

Interception signing and origin verification have separate inputs. This guide
covers downstream credentials, the interception CA lifecycle and captured evidence.
The [network profile](network-profiles.md) selects settings;
[negotiation](chromium-negotiation.md) defines upstream offers, and
[the verifier](chromium-verifier.md) applies the chosen [root stores](root-stores.md).

## Interception credentials

BoringSSL selects a compatible ML-DSA leaf or ECDSA P-256 fallback from the
client's offer. Each TLS leg negotiates independently: an origin's algorithm
does not force the client-facing leg to use it, and downstream support does not
change upstream verification.

The default interception resolver caches in-memory ML-DSA-44/65/87 and P-256
leaves per validated host. Capacity counts hosts, with at most four key variants
per host. Expired variants are removed before reuse; host eviction removes all
of its variants.
Existing custom resolvers may continue returning one certificate through
`resolve`; `resolve_credentials` allows ordered alternatives for one identity.
The standalone `ca issue` command issues P-256 leaves.

The generated interception root uses ECDSA P-256. An ML-DSA leaf can sign the TLS
handshake while its issuer signs the certificate with ECDSA. Hybrid exchange
and an ML-DSA handshake therefore do not establish a fully post-quantum trust
chain. Chromium's [post-quantum authentication roadmap](https://www.chromium.org/Home/chromium-security/post-quantum-auth-roadmap/)
covers additional PKI work; PQ root and Merkle Tree Certificate migration are
outside the supported model.

## Recorded connection evidence

TLS evidence belongs to a physical connection and its client or upstream leg.
Certificate views distinguish interception credentials, origin paths and client
authentication, using recorded trust rather than re-verifying on inspection.
Connection evidence also records whether H2/H3 ALPS was negotiated and the exact server value.
The Connection inspector decodes SETTINGS and read-only `ACCEPT_CH` preferences,
retaining original bytes in Hex. Missing ALPS evidence is unavailable, rather
than inferred from the configured offer. See [H2/H3 ALPS](alps.md).
Successful handshakes record the negotiated group and ID, key-exchange type,
local and peer handshake signature schemes when available, session resumption,
HelloRetryRequest, protocol and cipher. Certificate inspection shows the
credential actually selected by BoringSSL, including its ML-DSA key variant.
Configured preferences alone never establish a negotiated algorithm.

On TLS 1.3 resumption, the group describes the new handshake. TLS 1.2 resumption
performs no fresh key exchange; its retained group is labeled **Original session
group** and **Original session group ID**, with **Not performed (TLS 1.2 session
resumed)** as the key-exchange status. A retained peer signature
is labeled **Original peer handshake signature**; the current peer signature is
**Not sent (session resumed)**. A chain restored from the TLS session is labeled
`resumed-session` rather than presented on the new connection. Reused HTTP
requests retain the evidence of their shared physical connection.

Native captures preserve these public facts through compression, encryption and
random-access loading. Missing algorithm evidence shows **Unavailable**, with no inference from the
certificate key or cipher name. See [testing](testing.md#post-quantum-tls) and
the [handshake benchmark](performance.md#post-quantum-tls-handshakes).

Both SAZ profiles retain each leg's exchange group, handshake signatures and
resumption facts in conventional SessionFlag metadata and readable connection
summaries. Transmog restores those recorded facts on import. Extended SAZ and
TMCap also preserve the complete public certificate paths and richer connection
evidence; compatibility SAZ does not include the public DER definitions.
XML-incompatible text is rendered as marked Unicode escapes in SAZ metadata and
generated negotiation summaries. Import restores the exact original values,
including NUL, rather than interpreting unmarked literal escape text.

The inspector defaults to the latest successful upstream connection, with the
latest upstream attempt as fallback when none succeeded. Selector labels include
the role, outcome and connection identity so failed attempts remain distinct.
When the same certificate fingerprint appears more than once, an available
complete certificate takes precedence over an earlier fingerprint-only reference.
Its connection view starts with a recorded protocol/group/cipher summary and an
ordered negotiation and verification list. Connection policy and trust provenance,
and additional imported metadata, have separate disclosures. Conflicting recorded
values produce a warning and retain the alternative in the metadata disclosure.
The inspector shows invisible controls, including NUL, as Unicode escapes, with
a note when presentation differs from the recorded text.
The original values remain unchanged in TMCap and SAZ exports.

### TLS algorithms in Traffic

The **TLS algorithms** column in **TLS certificates** checks established
upstream connections, including connections reused by multiple requests.
It reads the current negotiated group and checks peer and local handshake
signatures for ML-DSA and SLH-DSA. The column is independent of **P-256 CA**. Open
**Details → Connection** to see each connection's evidence.

| Result | Interpretation |
| --- | --- |
| **PQC · X25519MLKEM768** | Hybrid key exchange combining X25519 and ML-KEM-768. |
| **PQC · ML-DSA-65** | A handshake signature used ML-DSA-65. The key exchange can still be classical. |
| **Classical · X25519** | X25519 was the negotiated group. This label describes only the key exchange. |
| **No new exchange** | TLS 1.2 or earlier resumed a session without a new key exchange. |
| **Unknown exchange** | No usable group was recorded, or the name and ID disagree. |
| **N/A** | No established upstream TLS connection applied to this request. |

**PQC** identifies a post-quantum component of the handshake. Certificate trust
and certificate signatures are separate questions. Hover over a **+N** result
to see all distinct labels, including any classical groups. Filters and row
colors also apply to the additional labels.

The column recognizes [IANA TLS identifiers](https://www.iana.org/assignments/tls-parameters/)
for X25519, X448, P-256, P-384, P-521, ML-KEM-512/768/1024, the hybrid groups
4585–4591, and the two historical Kyber768 draft groups. It shows each
ML-DSA variant separately and groups SLH-DSA parameter sets under one label.

Chromium NetLog imports retain the numeric group and peer signature from a
completed SSL connection, even if a later read fails. When a socket negotiates
again, the importer keeps the certificate evidence for the selected handshake
separate from earlier and unfinished attempts. A failed handshake alone does
not count. TLS 1.3 resumption can show a fresh group. A resumed session
with no recorded version shows **Unknown exchange**. Original session groups
and signatures do not count.

### P-256 CA in Traffic

The [Chrome Root Program announcement](https://groups.google.com/a/ccadb.org/g/public/c/E4M_IG6VT_o)
describes a planned restriction on P-256 CA keys in server paths to Chrome Root
Store anchors starting March 15, 2027 in Chrome 164. The bundled **P-256 CA**
column describes the path recorded at capture time. A browser can build a
different path. This feature leaves trust decisions and connection handling unchanged.

For each established upstream connection, Transmog checks the verified server
path after the leaf, including intermediate CAs, cross-certificates and the
trust anchor. It reads the EC public key's named curve from the certificate
([RFC 5480](https://www.rfc-editor.org/rfc/rfc5480.html#section-2.1.1.1)).
A P-256 leaf, handshake group, signature algorithm, client certificate or local
interception credential cannot trigger a match. Reused requests share the
connection's result. Counts are per request.

| P-256 CA | Evidence for this request |
| --- | --- |
| **Yes · public root** | A CA matched and the anchor was in the recorded Chromium public TLS root set. |
| **Yes · other root** | A CA matched and the anchor was outside that set, for example a private CA. |
| **Yes · root set unknown** | A CA matched on a verified path but root membership is unclear. |
| **Insufficient evidence** | Missing or conflicting evidence prevents a conclusion. Examples include opaque tunnels and fingerprint-only captures. |
| **N/A** | The request used plain HTTP or had only failed connection attempts. |
| **No match** | All applicable paths were checked and none contained a P-256 CA. |

A single matching CA suffices for a positive finding. A negative requires
complete evidence. A recorded path that repeats the leaf as an issuer is
inconsistent and yields **Insufficient evidence**. Multiple connections can
contribute different labels.
A recorded verification path qualifies on resumption. A restored or
[peer-supplied list](https://www.rfc-editor.org/rfc/rfc8446.html#section-4.4.2)
alone stays **Insufficient evidence** because it can omit a root or include unused certificates.
Public membership comes from the recorded verifier result or Chromium NetLog's
`is_issued_by_known_root` on a verified path. Missing or conflicting membership
leaves root membership unknown. Transmog does not fetch issuers or reverify the capture.

In **Details → Certificates**, look for **P-256 CA** beside the connection
and each matching issuer in the server chain. The leaf is selected initially.
Select a marked issuer to inspect its named curve and fingerprint. The
**Connection** tab lists each matching subject and its depth, counting the
leaf as zero.

## Interception root lifecycle

Generating or loading an interception CA does not itself grant upstream trust.
Installing it is an explicit operator action; a root installed in a selected OS
or local trust store can also be trusted for origin verification. Test installers
use the current-user store, record the exact SHA-256 thumbprint, and remove only
that certificate. The local live-browser harness may retain its explicitly
installed test CA across runs to avoid repeated Windows consent dialogs; every
run verifies it read-only, and the dedicated teardown removes the exact root.

Routine telemetry records fingerprints and verification results, not private
keys or full subject names. There is no global accept-invalid-certificate mode.

Durable interception CA private-key files use a versioned, OS-protected format.
Windows encrypts the key with current-user DPAPI, with UI disabled and without
machine-wide decryption. macOS and Linux encrypt with AES-256-GCM using an
independent random wrapping key for each file, held in the user's macOS Keychain
or Linux Secret Service. The file contains ciphertext, a nonce and a credential
identifier; it contains no wrapping secret. Copying the key file alone to another
user or computer therefore does not give the recipient the signing key. This
mitigates accidental sharing, not access by software already running as that user.

New desktop and CLI roots are protected before any key bytes reach disk. The
desktop migrates its existing PEM key at startup and verifies protection before
starting the proxy. CLI persistent roots migrate when reused; `serve`, `ca issue`
and `ca protect --ca-cert ca.pem --ca-key ca.key` also validate and migrate legacy
keys. Migration atomically replaces only the private-key file, after checking
that it matches the public certificate, preserving the certificate fingerprint
and existing trust. Older copies of a plaintext key remain sensitive; migration
does not erase backups or guarantee physical erasure of previous disk blocks.

Transmog reads protected keys directly into memory for signing. Protected key
files are not PEM inputs for other tools. Credential-store failures, unsupported
formats, corruption or missing credentials fail without plaintext fallback or
silent CA replacement. Linux requires an available, unlocked Secret Service;
macOS requires access to the user's Keychain. A failed protection step retains an
existing key for retry. CLI root cleanup deletes its external wrapping secret
along with the key file; ephemeral CLI roots continue to keep keys only in memory.

Desktop startup and live HTTPS enablement check that the certificate is a
currently valid CA and matches its private key. Manual proxy can use this CA
when Windows trust status is unavailable. The target app still needs to trust
the public certificate. System proxy requires verified current-user trust.

Desktop certificate setup, startup, and live HTTPS enablement use the recorded
SHA-256 identity. System proxy checks Windows trust for that identity, and each
new decrypting listener checks the fingerprint of the certificate it loads.
If the managed files contain a different CA, Settings offers the existing reset
flow.

When Windows DPAPI cannot decrypt the saved key, the desktop explains that the
key is unlikely to be recoverable and offers **Reset certificate and set up
again**. This explicit flow removes only the recorded root from current-user
trust, deletes its files and creates a protected replacement. System proxy
setup then asks Windows to trust the replacement. In Manual proxy, choose
**Trust for my Windows account…** or configure the app with the copied public
certificate path. Canceling or failure to remove the old root leaves its material and
ownership record intact; a failed trust prompt leaves the replacement available
for another setup attempt.

For private origins and hermetic tests, `transmog-cli serve
--upstream-ca-cert roots.pem` augments the OS-enumerated roots with one or more
PEM certificates before constructing the immutable BoringSSL snapshot. It does
not replace public roots, mutate an OS store, or enable invalid-certificate
acceptance; chain, identity, validity, and usage verification are unchanged for
Hyper and quiche. `transmog-cli ca issue --ca-cert ca.pem --ca-key ca.key
--identity HOST_OR_IP --cert leaf.pem --key leaf.key` issues a short-lived leaf
with the requested DNS or IP identity for controlled origins. The resulting
private key has the same handling requirements as any server key and should not
be checked in.

The guided CLI `record` command installs its public interception root with
explicit consent and removes it after an ephemeral run. Its fresh private key
stays in memory; `--persistent-root` opts into a protected key and reused root.
Windows installation targets current-user trust, macOS uses the login keychain,
and supported Linux trust stores use their normal update tools through `sudo`.
`--no-install-root` leaves trust setup manual. Cleanup retains exact public
identities when removal cannot be completed. See the
[support capture guide](cli-support-capture.md#certificates-and-interrupted-runs).

The lower-level `serve` and `ca` commands leave trust installation and removal
to the operator. With the release binary, generate a CA without repository
scripts:

```powershell
.\transmog-cli.exe ca generate --cert .\transmog-ca.pem --key .\transmog-ca.key
```

Install only the public certificate in the client's trust store, retaining the
printed `CA_SHA256` to identify it for removal. These operator-created CAs are
not owned by `roots cleanup`. See [manual proxy setup](cli.md#run-a-manually-configured-proxy).

For developers working in this checkout, the Windows scripts provide an
explicit, reversible test workflow with that generated public certificate:

```powershell
$install = pwsh ./scripts/install-ca-user.ps1 -CertificatePath ./transmog-ca.pem
# Save the CA_SHA256 value emitted above.
pwsh ./scripts/uninstall-ca-user.ps1 -Sha256 <saved-sha256>
```

The test installation script targets only `Cert:\CurrentUser\Root`. It requires
a CA Basic Constraints extension and verifies exactly one SHA-256 match after
installation. Uninstallation enumerates by that SHA-256 digest, refuses an
ambiguous match, removes only that certificate, and verifies that no match
remains. It never uses a subject-name wildcard and never opens the machine
store.

Installing an interception CA gives this process the ability to read and
modify TLS traffic for clients that trust it. Keep the OS-protected private key
accessible only to the owning user, do not log or transmit it, and
remove ordinary one-off roots immediately after use. For the durable
live-browser root, run `scripts/remove-live-test-ca.ps1` as soon as repeated
live testing is complete. Certificate-pinned applications are unsupported;
Transmog does not bypass pinning.
