# Transport dependency patches

These are complete registry source archives, with small opt-in extensions for
Chromium serialization, isolated HTTP/1 response testing, and HTTP/3 TLS
application settings. The workspace uses a single pinned BoringSSL provider.

The HTTP/2 request extension selects plain HPACK strings for headers and
trailers whenever Huffman coding would tie or expand the input. The quiche
client option shuffles local transport parameters before TLS and uses two
32-bit draws for the reserved HTTP/3 setting. The H3 adapter supplies the
reserved parameter payload.
See the [Chrome comparison](../../docs/chromium-comparison.md#after-the-serialization-changes)
for measured results and the remaining protocol differences.

`sources.json` pins each registry version and the archive checksum from the
original Cargo.lock. Original licensing and copyright files remain in each
crate. `patches/` is the complete local delta, and each generated snapshot has
a receipt covering its source, patch and every file. Portable build preflight
rejects modified or incomplete snapshots.

Desktop Credits and generated third-party notices include these path dependencies.
The CycloneDX SBOM records the original registry archive and its checksum as the
ancestor, embeds the exact local patch, and records patch and snapshot-receipt
checksums. A `patch_sha256` package-URL qualifier distinguishes the patched build
from the registry release of the same version.

Verify with `python scripts/vendor-transport.py --check`. Regenerate with
`--regenerate`, optionally supplying `--archive-dir` pointing at Cargo's registry
cache. Regeneration verifies checksums, rejects unsafe archive entries, applies
patches in an isolated staging tree and replaces each snapshot recoverably.

To change a patch, edit the vendor tree, then use `--record-patches --archive-dir
PATH`. This records the entire difference and regenerates the snapshots; review
the patch before committing. To roll upstream, update the exact version and
independently verified registry archive checksum in `sources.json`, adjust the
workspace version and patch, regenerate, update Cargo.lock, and run the affected
wire/interoperability tests and local Chromium comparison. Remove each local
patch as soon as an upstream release exposes the required capability.

Run `python scripts/test-transport-patches.py` for focused quiche regressions in
an isolated source copy. The runner uses the workspace features, verifies the
shared TLS pins and uses a separate test-only lockfile (including upstream
development dependencies). Use `--update-lock` after a roll and review that
lockfile separately. The production Cargo.lock stays unchanged.

Use `--package hyper` or `--package h2` for their full library suites. Use
`--filter ""` for all quiche tests or `--filter SUBSTRING` to narrow any suite.
A filter that matches no tests fails the check.

The h2 registry archive excludes HPACK test data. When those tests are selected,
the runner fetches the fixtures from the exact Git commit recorded in the
verified h2 archive. For offline runs, pass `--h2-repository PATH` pointing to
a local h2 Git repository containing that commit.
