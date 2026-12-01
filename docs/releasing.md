# Toolkit releases

A protected `vMAJOR.MINOR.PATCH` tag first waits for the reusable CI workflow
to pass native platform, desktop, Rust, SDK/contract, and chart checks. It
then publishes a compatibility release, a
multi-architecture server image, a separate Platform entitlement API image, an OCI Helm chart, installable TypeScript and
React npm tarballs, a Python wheel and source distribution, checksums, the
OpenAPI contract, a versioned reusable Rust library bundle, an independently
verifiable versioned desktop toolkit source bundle, and source archives for the
Rust server/workers. Package
versions are set from the release
tag in the isolated release workspace. The generated `compatibility.json` and
`build-manifest.json` record the server image and OCI chart digests, source
commit, and what the release actually contains. The packaged chart deploys the
server image by digest; the chart defaults to its app version only for local
development and chart validation. Release creation refuses to replace an existing
GitHub release for the same tag.

`proctoring-rust-libraries-<version>.tar.gz` contains an independently
buildable Cargo workspace for the versioned contracts, client core,
entitlement builder, and analysis runtime crates. The bundle is built from the
tagged source, contains per-file SHA-256 provenance in `rust-libraries.json`,
and its artifact digest is repeated in `compatibility.json` and `SHA256SUMS`.
A packaging command checks that `HEAD` matches the supplied source commit and
that the bundle's source paths have no tracked or untracked changes before it
creates the artifact.
A thin host wrapper downloads and verifies the release artifact, extracts it
outside its source repository, and references the exact-version crate paths in
its build workspace; it keeps its own `Cargo.lock` for third-party dependencies.
This avoids checking toolkit implementation into the host repository.

`proctoring-desktop-toolkit-<version>.tar.gz` contains the Tauri command layer,
React participant UI, native macOS/Windows/Linux sources, and the exact-version
contracts, client-core, and analysis crates they depend on. It preserves the
relative paths used by Cargo, Swift Package Manager, and the frontend build.
The generated `desktop-toolkit.json` pins every included file to SHA-256 and
records the source commit and versions. `scripts/verify_desktop_toolkit.py`
ships inside the bundle and checks the extracted files. The release's
`SHA256SUMS` authenticates the archive itself; verify that checksum before
running the in-bundle verifier. The manifest also declares local analysis
assets explicitly. Current desktop source bundles contain neither local
analysis runtime libraries nor model weights, so model-backed analysis must
report unavailable. The verifier rejects a bundle that claims those assets are
available without listing both runtime and model files in its hashed file
inventory.

A branded wrapper downloads and verifies the bundle, extracts it into an
isolated build workspace, overlays host-owned Tauri branding/configuration,
and builds from that exact toolkit version. It does not vendor or copy the
implementation into the host repository. The bundle includes its npm and Cargo
lockfiles, with first-party package versions stamped to the release tag. CI
extracts the artifact, runs the file verifier, builds the frontend, resolves
the Cargo graph, and compiles/tests the Tauri app on Linux. The ordinary desktop
matrix also builds on Windows, macOS, and Linux.

The Rust library bundle does not include the server, but the desktop source
bundle contains the client-facing Tauri and native implementation. Both bundles
remain source-only; they are not signed installers.

The desktop source bundle includes native recording paths for standalone
fMP4. Linux links libav, and a clean install must provide compatible libraries.
Package, device, restart, synchronization and LiveKit qualification remain
required before publishing participant installers. Signed staging and stable
builds run separately in the trusted branded-client build environment.
Approved model packages are also still required for model-backed detectors.

The Tauri shell now has a signed updater plugin and a manual check/install
surface. Branded-client CI must use `desktop/scripts/build-tauri.sh` with an
explicit `staging` or `stable` channel, the channel endpoint template, the
matching `PROCTORING_UPDATER_PUBLIC_KEY`, and `TAURI_SIGNING_PRIVATE_KEY`
(plus its password when needed). Build the two channel packages from the
same pinned toolkit archive and branded source revision. Each embeds its own
endpoint and keeps the shared verification key. Test the matching staging
artifact and publish the matching, signed stable artifact. The installer and
update feed must preserve the application identifier and local journal.
The generated updater config is ignored by Git and applied after host
branding. The updater binds the published version to the artifact signature and
rejects downgrades. Keep the signing secret in the trusted client build
environment.
No endpoint hostname or signing key is published by this toolkit repository.
The release attaches the metadata-only [model manifest](model-manifest.json); its
verification and approval workflow is documented in [model provenance](model-provenance.md).
These fields in the compatibility manifest must change only after the platform
matrix, signing, updater migration, and model redistribution checks pass.
BeloAI pins the server image by digest and the chart by version in its own
infrastructure repository; it brands, signs, and promotes clients through its
own release process.

The multi-architecture server image carries BuildKit provenance and an SBOM.
GitHub artifact attestations bind the image digest in GHCR and each file in the
release bundle to this tagged workflow run. Verify a downloaded release
artifact and image before pinning them in BeloAI:

```sh
gh attestation verify proctoring-rust-sources-<version>.tar.gz --repo BelOAI/proctoring
docker login ghcr.io
gh attestation verify oci://ghcr.io/beloai/proctoring-server:<version> --repo BelOAI/proctoring
```

The attached `SHA256SUMS` covers every file attached to the release. A tag
build is a toolkit artifact release, not a production deployment or evidence
that capacity qualification has passed.

The server image requires externally managed PostgreSQL and S3-compatible
credentials. Never publish production secrets or participant data as release
artifacts.

The `proctoring-platform-entitlements` image is a trusted Hydra consent helper,
not a replacement for BeloAI's eligibility system. It requires a separately
authorized projector to maintain the normalized registration, current consent,
recording-window, scope, capture-policy, and season-retention rows. It is not
part of the proctoring server Helm chart; BeloAI must deploy it with its own
database access, network policy, and Hydra service credential after connecting
the host projector.
