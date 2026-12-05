# Toolkit releases

See [downloads and compatibility](releases.md) for the current toolkit release.

## Server and Helm releases

Run **Publish server and Helm chart** on `main` with an unused version.
The workflow tests the server with PostgreSQL and S3Mock, tests the analysis
worker image on amd64 and arm64, and installs, upgrades and rolls back the
packaged chart in KinD. It then publishes the tested chart and image digests
to GHCR under the supplied version. The `server-release-<version>` Actions
artifact contains the source SHA, digest references and package checksums.
The chart is published to `oci://ghcr.io/beloai/charts/proctoring`. Check
`anonymous_access_verified` in the release manifest to see if public pulls
were verified. If the registry requires credentials, authenticate Helm and
configure Kubernetes image pulls separately. The quickstart also shows how
to deploy the chart and your own image from a pinned source revision.
[Deployment guide](deploying.md#install-the-versioned-release)

## Full toolkit releases

Create an immutable `vX.Y.Z` tag after the same SHA passes the main push and
the manual `CI` run with `extended=true`. The main push must also publish
the test-build manifest. The release verifies both runs through GitHub Actions. The release workflow refuses to replace an existing
GitHub Release and publishes only from that tagged source commit.

## Release contents

- Six unsigned desktop installers: Linux `.deb` for Ubuntu 22.04 and 24.04,
  `.rpm`, and AppImage; Windows x64 NSIS `.exe`; and Apple Silicon macOS
  `.dmg`. Intel macOS DMG is excluded. Each installer has a SHA-256 digest,
  runner metadata, and the tagged source commit SHA in `build-manifest.json`.
- Public npm packages: `@beloai/proctoring-sdk` and
  `@beloai/proctoring-review` in GitHub Packages. Their package tarballs are
  also attached to the GitHub Release.
- Python wheel and source distribution, Rust library/source bundles, desktop
  toolkit bundle, OpenAPI contract, model manifest, compatibility manifest,
  and release checksums as GitHub Release assets.
- Multi-architecture GHCR images for the server, analysis worker, and optional
  Platform entitlement API; an OCI Helm chart pinned to those exact digests.
  The release builds each architecture on a native runner and verifies the
  combined image indexes before promoting them to the release version.
  The build manifest records the source SHA and image/chart digests, and the
  workflow verifies anonymous pulls of every image and the chart by digest.
  GHCR supports anonymous pulls for public Container registry packages. New
  packages may be private, so an organization package administrator must set
  each image package and the `charts/proctoring` chart package to Public. The
  release workflow fails before creating the GitHub Release if any pull is
  denied; it does not change package visibility.

Release publication does not deploy services. It does not sign or notarize
desktop installers and does not publish a Tauri updater feed. Model bytes stay
out of public packages until their license, provenance, and redistribution
rights are approved.

## Qualification scope

`build-manifest.json` marks release qualification as `virtualized-ci-only`.
The release workflow checks hosted-runner builds, installer smoke starts,
artifact checksums, and anonymous digest pulls. This does not qualify physical
devices, signing or notarization, production parity, or operational readiness.

## Recover SDK publication

If npm publication fails before the chart or images are pushed, the bootstrap
workflow can publish the SDKs for the existing tag. Dispatch it from `main`
with the tag's version and exact `source_sha`. It requires successful main
push CI for that commit and verifies the registry downloads. Retry the failed
release job on the original tag. It compares the registry checksums with the
tarballs rebuilt from that tag before continuing.

## Rollback boundary

A failed release workflow does not roll back already published immutable
package versions, image tags, or chart versions. Fix the source and publish a
new version; never reuse a tag or package version. A release is complete only
when all assets, package versions, digests, chart, checksums, and attestations
are present for the same source commit.
