# Toolkit releases

Create an immutable `vX.Y.Z` tag on a commit that has passed the required
`proctoring-ci` check. The release workflow refuses to replace an existing
GitHub Release and publishes only from that tagged source commit.

## Release contents

- Unsigned desktop installers: Linux `.deb`, `.rpm`, and AppImage; Windows
  NSIS `.exe`; macOS `.dmg` for x64 and Apple Silicon. Each file has a
  SHA-256 entry and runner/source metadata.
- Public npm packages: `@beloai/proctoring-sdk` and
  `@beloai/proctoring-review` in GitHub Packages. Their package tarballs are
  also attached to the GitHub Release.
- Python wheel and source distribution, Rust library/source bundles, desktop
  toolkit bundle, OpenAPI contract, model manifest, compatibility manifest,
  and release checksums as GitHub Release assets.
- Multi-architecture GHCR images for the server, analysis worker, and optional
  Platform entitlement API; an OCI Helm chart pinned to those exact digests.
  The build manifest records the source SHA and image/chart digests.

Release publication does not deploy services. It does not sign or notarize
desktop installers and does not publish a Tauri updater feed. Model bytes stay
out of public packages until their license, provenance, and redistribution
rights are approved.

## First npm package publication

GitHub Packages creates npm packages as private by default, even when the
source repository is public. On the first tagged release, the workflow
publishes both exact npm tarballs, then stops before publishing the GitHub
Release unless both packages are Public. An organization package administrator
must set both packages to Public in package settings and rerun the same tag;
the workflow verifies and reuses the already-published tarballs. GitHub
documents this as a one-way change: a public package cannot later be made
private. Later versions publish through `GITHUB_TOKEN` with `packages: write`.

## Rollback boundary

A failed release workflow does not roll back already published immutable
package versions, image tags, or chart versions. Fix the source and publish a
new version; never reuse a tag or package version. A release is complete only
when all assets, package versions, digests, chart, checksums, and attestations
are present for the same source commit.
