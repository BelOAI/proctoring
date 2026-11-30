# Toolkit releases

A protected `vMAJOR.MINOR.PATCH` tag first waits for the reusable CI workflow
to pass native platform, desktop, Rust, SDK/contract, and chart checks. It
then publishes a compatibility release, a
multi-architecture server image, an OCI Helm chart, installable TypeScript and
React npm tarballs, a Python wheel and source distribution, checksums, the
OpenAPI contract, and source archives for the Rust server/contracts, Tauri
shell, and native capture backends. Package versions are set from the release
tag in the isolated release workspace. The generated `compatibility.json` and
`build-manifest.json` record the server image and OCI chart digests, source
commit, and what the release actually contains. The packaged chart deploys the
server image by digest; the chart defaults to its app version only for local
development and chart validation. Release creation refuses to replace an existing
GitHub release for the same tag.

The current desktop artifact is source-only. macOS capture-to-journal, Linux
Wayland and X11 display/audio-to-journal, and Windows H.264/AAC segment and
staged recovery slices are linked into Tauri. Linux FFmpeg is not bundled, and
packaged parity, Linux physical-camera capture, and native LiveKit publish and
subscribe remain unqualified. Windows camera samples now reach the gaze runtime
through the bounded analysis worker and persist explicit unavailable or
uncalibrated events without screen coordinates. Windows, macOS, and Linux now
have bounded camera sampling and participant calibration flows, but gaze
accuracy, helper/model approval, and packaged behavior remain unqualified. The post-session worker now
writes speech-overlap findings through a pinned native helper seam; no helper,
model, or detector quality is approved or qualified. Windows native target
compilation and packaged recovery also remain unqualified. This workflow therefore does
not publish installers. Signed staging/stable client builds are
performed separately by the trusted branded-client build wrapper. No approved
reproducible model bundle is configured, so models are also explicitly marked
as unpublished.

The Tauri shell now has a signed updater plugin and a manual check/install
surface. Branded-client CI must use `desktop/scripts/build-tauri.sh` with an
explicit `staging` or `stable` channel, the channel endpoint template, the
matching `PROCTORING_UPDATER_PUBLIC_KEY`, and `TAURI_SIGNING_PRIVATE_KEY`
(plus its password when needed). The same key pair is used by both channel
builds so a signed staging artifact can be promoted without re-signing. The generated
updater config is ignored by Git and is created only for that build. The
updater requires the artifact signature to bind the published version and
rejects downgrades. Promotion copies the already-signed artifact and matching
manifest between the channel endpoints; it must not re-sign with a different
key. Keep the signing secret in the trusted client-build environment.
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
