# Record a trace for support

Use the CLI to record what happens while you reproduce a problem. It saves a
local `.tmcap` file you can open in Transmog and review before sharing.

## Get the Windows CLI

The Windows installer includes `transmog-cli.exe`. For a standalone copy,
download `transmog-cli.exe` (x64) or `transmog-cli-arm64.exe` (ARM64) from
the [release assets](https://github.com/erik-anderson/transmog/releases).
The examples use the installed filename. For the standalone ARM64 download,
substitute `transmog-cli-arm64.exe` in the PowerShell commands. Open PowerShell
in the folder containing the executable.

Right-click the executable, choose **Properties → Digital Signatures**, then
open the signature details and confirm Windows says it is valid. Compare the
signer with the publisher named in that release's notes. Resolve a missing or
invalid signature, or a different publisher, with your support contact first.

You can also check the signature in PowerShell.

```powershell
$signature = Get-AuthenticodeSignature -LiteralPath .\transmog-cli.exe
$signature.Status
$signature.SignerCertificate.GetNameInfo(
  [System.Security.Cryptography.X509Certificates.X509NameType]::SimpleName, $false)
```

The status should be **Valid**, with the release's expected publisher. If you
also downloaded the release checksums, compare SHA-256 using
`Get-FileHash -Algorithm SHA256 .\transmog-cli.exe`. A matching checksum checks
the downloaded bytes; the trusted signature identifies the publisher.

## Record the problem

Choose a new filename in a writable folder. On a fresh setup, the CLI records
cookies and credential headers. Add `--redact` to hide the four header values
listed under [recording preferences](#recording-preferences). This choice
also applies to later recordings. URLs and bodies can still contain private data.

```powershell
.\transmog-cli.exe record --output .\support-trace.tmcap
```

1. Answer **yes** when asked to install the public HTTPS interception root.
   Approve the Windows certificate prompt. If setup fails or you dismiss the
   prompt, the CLI offers another attempt in the same run.
2. When the console says **Recording**, reproduce the problem in the affected
   application. Windows proxy settings are configured automatically. Apps with
   their own proxy configuration need the address printed in the console; some
   apps also use a separate certificate store or certificate pinning.
3. Press **Ctrl+C once** in that console. Transmog restores the previous proxy
   settings, finishes requests already in progress, and saves the trace. A
   long-lived connection can keep the capture finishing; press **Ctrl+C again**
   to terminate unfinished work and save the available evidence instead.
4. Approve the certificate removal prompt if one appears. Wait for **Trace
   saved**, then open `support-trace.tmcap` through Transmog's **Files → Import traffic…** or
   **Files → Import into separate viewer…**. Review the capture before sharing the file with your support contact.

## Recording preferences

On a fresh setup, `record` retains response bodies, byte counts and the first
25 MB (25,000,000 bytes) of each request body. Larger requests still reach the
server. The trace file has no fixed size limit.

If the recorder misses an event, it can lose track of the request body position.
With a request limit enabled, it then stops saving request bytes for that
exchange. It still records subsequent byte counts and response bodies.

| Recording preference | Option |
| --- | --- |
| Redact Authorization, Proxy-Authorization, Cookie and Set-Cookie header values | `--redact` |
| Retain those header values | `--retain-sensitive` |
| Limit retained bytes per request body | `--request-body-limit BYTES` (positive integer, default `25000000`) |
| Remove the request-body capture limit | `--unlimited-request-bodies` |

These four options update your recording preferences. Check the settings
printed in the console before reproducing the issue.

## Certificates and interrupted runs

To record connection information without installing a certificate, use
`record --output trace.tmcap --no-decrypt-https`. All callers' HTTPS
connections retain destinations and outcomes but no decrypted contents;
ordinary HTTP can still be inspected. No CA is created, installed, or removed
for this run. Windows system-proxy mode still restores routing. This differs from
`--no-install-root`, which keeps HTTPS decryption enabled and leaves certificate
trust setup to you.

Use repeatable `--process NAME` to focus on specific executables, or repeatable
`--exclude-process NAME` to leave applications such as pinned TLS clients
uninspected. These options are mutually exclusive and apply only to the current
run. Excluded CONNECT tunnels retain connection summaries without headers or
contents; other excluded HTTP produces no captured records. See
[CLI caller and HTTPS selection](cli.md#select-callers-and-https-inspection).

The default root is ephemeral: its private key stays in memory and is never
written to disk. Public recovery records include run identity, certificate validity,
trust-store scope, lifecycle state, key-storage mode and cleanup attempts/outcome.
They contain no private-key bytes. The CLI attempts to remove its trusted public
certificate after the capture, including after setup or recording failures.
Failed removal retains recovery records for retry. Public certificate and
ownership records live separately from the desktop in
`%LOCALAPPDATA%\Transmog-cli`. Windows proxy recovery also has its own CLI journal.

A system-proxy recording restores interrupted Windows proxy settings before
starting. Manual recordings leave prior journals available for explicit recovery
with `roots cleanup`. Before applying proxy settings, the CLI attempts to
register current-user logon recovery. Capture can proceed if registration fails.
Successful restoration removes that task.
Recordings with HTTPS decryption retry old-root removal after an interruption
or dismissed removal prompt. `--no-decrypt-https` leaves certificate cleanup for
a later decrypting recording or `roots cleanup`. Failed removal keeps the exact
identities needed for later cleanup. Cleanup does not require an old ephemeral
key: each ordinary decrypting capture generates a fresh root and keeps its new
key in memory. To retry cleanup directly:

```powershell
.\transmog-cli.exe roots cleanup
```

For repeated captures on your own test machine, explicitly opt into persistence:

```powershell
.\transmog-cli.exe record --persistent-root --output .\next-trace.tmcap
```

This retains a protected private key and reuses a valid CLI root on subsequent
`--persistent-root` runs. A root expiring within seven days, not yet valid, or
missing/mismatched key material is retired and replaced. Its key is removed;
its public identity stays available until OS cleanup succeeds. Ordinary
ephemeral runs still use a fresh root. Older pending/retired roots are retried at
startup and completion of recordings with HTTPS decryption, without immediately
repeating a canceled prompt for the root used by the current capture. To remove
persistent roots and their keys too:

```powershell
.\transmog-cli.exe roots cleanup --include-persistent
```

The CLI state directory is restricted to the current user before private
material is created. Do not share it with a support contact.

## Recover an interrupted capture

If the console or computer closed unexpectedly, keep `support-trace.tmcap`;
it may contain a recoverable, unsealed checkpoint. Live recording writes a
checkpoint about once a second without forcing disk-cache synchronization. Recent
uncommitted data can be lost after a process crash; power-failure durability is
not guaranteed. Restore CLI-owned proxy/certificate state first:

```powershell
.\transmog-cli.exe roots cleanup
```

This restores an interrupted Windows proxy journal before certificate prompts.
Persistent roots require `--include-persistent` to remove them. If cleanup is
canceled, public recovery metadata stays available for another attempt.

If proxy startup fails after the live capture file opens, Transmog attempts to
seal the setup metadata and reports the startup error. Any retained setup trace
contains zero exchanges.

The CLI reports certificate cleanup errors alongside the recording outcome. It
prints the saved trace path or the recovery path for a failed save when evidence
is available.

In Transmog, use **Files → Import traffic…** to open the leftover `.tmcap`. The viewer recovers
the valid prefix without changing the original and explains incomplete evidence
in **Capture details**. Use **Save copy…** and choose a new filename such as
`recovered-trace.tmcap`; each chunk is already compressed. Choose password
encryption when the recovered copy also needs protection. Review it, then
share the recovered copy. Missing bytes cannot be reconstructed.

For support staff who prefer console recovery:

```powershell
.\transmog-cli.exe capture inspect --input .\support-trace.tmcap
.\transmog-cli.exe capture seal --input .\support-trace.tmcap --output .\recovered-trace.tmcap
```

Run `seal` only when inspection reports an unsealed capture. It writes a new
file from complete records and omits an interrupted tail. Already sealed native
files can be imported directly and saved as a compressed copy in the desktop.

## Other platforms and manual setup

Run `./transmog-cli record --output support-trace.tmcap` in a terminal with a
Linux or macOS binary in the current directory. Configure
the affected application's HTTP and HTTPS proxy with the printed address, then
remove that configuration after stopping. Automatic host proxy configuration
currently applies to Windows. `--no-system-proxy` keeps Windows setup manual,
including when an earlier system run left a recovery journal. Use the printed
client address to configure the app. `LISTEN_ADDR` reports the bound socket
for scripts. `--listen 127.0.0.1:0` selects a free port.

On macOS, root installation uses the current user's login keychain and its OS
consent flow; cleanup specifies the exact SHA-256 identity. On Linux, supported
Debian/Ubuntu and Fedora-family trust stores use their normal certificate update
tools through `sudo`. This affects the system trust store and may require your
password. Apps that use another trust store need their own setup. See the
[Ubuntu trust-store guide](https://documentation.ubuntu.com/server/how-to/security/install-a-root-ca-certificate-in-the-trust-store/index.html)
and [Apple's security tool reference](https://github.com/apple-oss-distributions/Security/blob/main/SecurityTool/macOS/security.1).

Use `--no-install-root` for manual certificate setup; the public root path is
printed. In a noninteractive console, specify `--install-root` to explicitly
authorize the OS workflow or `--no-install-root`. OS consent is still required
where applicable, including with manual routing. `--no-decrypt-https` uses
HTTPS tunnels without an interception root.

To record from another device, pass both `--allow-remote` and `--listen IP:PORT`.
Use the recording computer’s LAN IP for `IP`. For Windows recording, also
pass `--no-system-proxy`. Set the device’s HTTP and HTTPS proxy to that LAN
address and the port printed when recording starts.

On Linux systems without a supported system trust store, a run with
`--no-install-root` can clean up its CLI-owned public files without invoking
system trust tools. Remove certificates installed manually in an application's
own trust store from that application yourself. Interrupted or older records
with possible system installation still retain their recovery identity when
system cleanup cannot be verified.

For manual proxy setup, CA tools, diagnostic proof IDs, and offline capture
commands, see [the CLI guide](cli.md). Use command help for the current options:

```powershell
.\transmog-cli.exe help
.\transmog-cli.exe help capture export
```

To include network configuration for a support investigation, add
`--include-network-context`. The trace records `ipconfig /all` on Windows,
interface/DNS/route context on macOS, or `ip` and `resolvectl` output on Linux.
This is optional because adapter addresses, DNS configuration and computer names
may be private. Collection is bounded and records any failures in the capture.
Open the saved trace and use **Files → Capture details** before sharing. To list or extract
the original saved context from the standalone CLI, use
[`context`](cli.md#read-recorded-context). It does not collect new configuration
or export traffic bodies. Encrypted input accepts `--password TEXT`, a password
file, or a masked prompt; add `--no-prompt` for a run that must not wait for input.

## Password protection

Enable AES-256 encryption for the recording:

```powershell
.\transmog-cli.exe record --encrypt --output .\support-trace.tmcap
```

The console masks the password and asks you to confirm it before certificate
setup. Keep the password to reopen the file; Transmog cannot recover it. Share
the password separately from the trace. Passwords are never saved in CLI
preferences or certificate recovery metadata.

For unattended captures, add `--encrypt --password-file <protected-file>`. The
UTF-8 file is read into memory (up to 4096 bytes; a final newline is ignored).
Protect that file yourself; Transmog does not delete or remember it. `record`
and `capture` commands do not accept password strings as command-line options;
the read-only [`context` command](cli.md#read-recorded-context) also accepts
`--password TEXT`.

`capture inspect` and `capture validate` ask for a password when needed, or
accept `--password-file` in an unattended run. `capture seal` preserves the
input's encryption and password. See
[input and output passwords](cli.md#input-and-output-passwords) before exporting
an encrypted capture: export without `--encrypt` writes unencrypted output,
and JSONL has no encryption option.

## Circular recording

```powershell
.\transmog-cli.exe record --circular-buffer auto --output .\recent-trace.tmcap
```

Ordinary recording streams every exchange to the trace. For just the latest
retained traffic, use `--circular-buffer auto`: the limit is half installed RAM
and retained encoded frames stay in memory until Ctrl+C saves them. An abrupt
process termination loses an unsaved memory buffer. Specify a custom limit such
as `--circular-buffer 512MiB`, `2GB`, or a positive byte count (at least 1 MiB).
Limits above half installed RAM use disk. `--circular-buffer unlimited` has no
buffer maximum and uses disk. Saved traces have no fixed file-size ceiling.
Disk recording reuses space in one temporary file. Encrypted runs also encrypt
the temporary frames. Eviction excludes old frames from the saved trace but
does not securely erase temporary storage.
Completed older exchanges are evicted first; if active traffic alone
exceeds the quota, older active evidence can be dropped without interrupting
forwarding. The saved trace’s metadata records eviction counts.

Circular recording checks that the destination directory exists and can accept
a temporary file before certificate or proxy setup. The final destination
appears only after a successful save. If it becomes unavailable while recording,
or another file takes that name, the CLI preserves the available native evidence
at a recovery path printed in the error. Inspect that file with `capture inspect`
and keep the password for an encrypted recording. Do not delete the recovery file
until you have reviewed or recovered it.

For [inspection and validation](cli.md#inspect-validate-and-recover-a-native-capture)
or [SAZ and JSONL export](cli.md#export-records-or-a-saz-archive), follow the CLI
guide. A sealed capture can still contain evictions or incomplete bodies;
validation checks file integrity rather than completeness of captured traffic.

## Guided profiles and issue markers

A support contact can provide a [support capture profile](support-capture-profiles.md)
with reproduction steps and suggested recording settings.
Validate it with `profile validate --input issue.json`, then use
`record --profile issue.json --output customer.tmcap`. Before recording, the
CLI shows which privacy and body settings it will use and where they came from.
Profile settings apply to that run. A profile's list of relevant hosts is a
guide for the investigation. Traffic from other hosts can also appear in the file.

During interactive recording, type `m` then Enter when the issue happens, or
`m short note`. Marking is disabled for redirected input. Ctrl+C behavior and
owned certificate/routing cleanup remain unchanged. Optional `--duration SECONDS`
uses the normal drain/second-interrupt path. Import the file to review incident
markers and collection gaps, then review the selected evidence before sharing.
