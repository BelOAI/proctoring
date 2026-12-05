# Maintain the documentation

Use Node.js 24. From the repository root, run:

```sh
npm ci --prefix docs
npm run dev --prefix docs
npm run build --prefix docs
```

The local dev URL includes `/proctoring/`. Edit the Markdown under `docs/`; keep API changes in their OpenAPI contracts. The build generates the API pages and download table.

## Update the documented release

1. Download `compatibility.json`, `desktop-installers.json`, and `SHA256SUMS` from the verified full release into `docs/.vitepress/release/`.
2. Confirm the canonical specs match the tag. Update the Helm and SDK examples to the same version.
3. Run the docs build and `npm run check:release --prefix docs` with authenticated GitHub CLI access. Verify each public download path and run the walkthrough with synthetic data.
4. Review the preview artifact before merging. After deployment, check the landing page, search, reference, and downloads on the Pages URL.

## Restore the published site

Revert the docs change on `main` to trigger a fresh deployment. If the build is failing, dispatch **Documentation** from `main` with the run ID of the last successful trusted Pages deployment. The workflow redeploys that run’s retained artifact. Retention is 30 days.
