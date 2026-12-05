# Try a session with Hydra

Use a disposable Linux desktop with Docker, KinD, Google Chrome, FFmpeg, Python 3, Node.js and the [native build prerequisites](../../desktop/README.md#build-and-install). The bench creates an isolated Hydra issuer, PostgreSQL database, and S3Mock bucket. Use synthetic identities and media.

## Submit evidence from the installed app

1. From the repository root, check that the `proctoring-bench` name is available for a disposable KinD cluster. Run the installed-app journey.

   ```sh
   npm ci --prefix desktop
   python3 scripts/demo-bench/bench.py --context kind-proctoring-bench run \
     --build-app --report /tmp/proctoring-demo-report
   ```

2. Inspect the report directory for the installed-app build details and both session reports. Check that uploads were confirmed before recording stopped and the server and local manifests match. See the [bench qualification notes](../qualification.md#hydra-desktop-demo-bench) for the report scope.
3. To verify replay after an interrupted upload and React Review playback, run **Installed Tauri E2E** in GitHub Actions with the short profile and the `demo` input enabled. Download the reconciliation and review reports from the same run. Confirm the recovered object matches its receipt and the browser review reports successful playback. Use `installed-demo-recovery.json` and `installed-demo-review.json` to compare the results.
4. Delete the disposable cluster you created for this run after saving its reports.

   ```sh
   kind delete cluster --name proctoring-bench
   ```

For a host application that connects to a deployed toolkit, follow the [runnable integration example](../integration-example.md). For production-like services, start with the [Kubernetes quickstart](../deploying.md).
