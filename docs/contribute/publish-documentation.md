# Publish the documentation

1. Install Node.js 24. From the repository root, run `npm ci --prefix docs` and `npm run build --prefix docs`.
2. Run `npm run preview --prefix docs`. Open the preview at the URL ending in `/proctoring/`. Review relevant pages on desktop and mobile and try search.
3. Open a pull request. Download the **documentation-preview** artifact from the **Documentation** workflow. Merge after required CI passes.
4. Open [the published site](https://beloai.github.io/proctoring/) after the Pages deployment. Check an entry page, a search result, rendered OpenAPI, and a download from the current release.

## Update the release

Replace the verified release metadata in `docs/.vitepress/release/`. Check the canonical schemas against the release and update the pinned dependencies in the runnable examples. Run `npm run check:release --prefix docs` using the authenticated GitHub CLI.

## Restore a previous deployment

Revert the docs change on `main` to rebuild the site. When a rebuild is blocked, run **Documentation** manually with the run ID of a successful deployment. The workflow can redeploy its artifact for up to 30 days.

## Publish toolkit artifacts

For a server-only release, run **Publish server and Helm chart** on `main` with an unused version. Compare the published chart digest and image references with the release manifest.

For a full toolkit release, verify the same commit passed the `main` CI run and an extended CI run. Create an unused `vX.Y.Z` release tag for that commit. Verify the published release has matching SDKs, images, chart, installer checksums, and build provenance. If part of an immutable release has already published, correct the source and use a new version.
