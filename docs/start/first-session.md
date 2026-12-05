# Run your first session

This walkthrough uses the isolated Hydra desktop demo bench. It creates a
throwaway identity provider, API, database, and S3Mock evidence store in a
KinD cluster. The installed Proctoring app uses synthetic display, camera, and
microphone sources. It exercises browser sign-in, admission, local recording,
upload, and submission without real participant data.

Follow these steps on a disposable Linux environment. For an organizer's
deployment, [deploy with Helm](../operate/deploy-with-helm.md), configure the
identity provider, and [install the desktop app](../record/install-desktop.md).

## Prerequisites

Use a disposable Linux workstation with Docker, KinD, kubectl, Google Chrome,
FFmpeg, Python 3, Node.js 22, and the [desktop native build
prerequisites](../record/build-desktop.md#configure-the-build). You need permission
to create a KinD cluster and bind the local loopback ports used by the bench.
The bench uses the explicit context name `kind-proctoring-bench`. Make sure it
is disposable and does not contain valuable workloads.

The bench compiles a special qualification build with virtual capture fixtures
and an isolated credential-store profile. Do not use that build with real
sessions. It supports Linux and macOS test hosts. The walkthrough commands
below are validated for Linux.

## Build and run the bench

From the repository root, install the desktop JavaScript dependencies and run
the bench.

```sh
npm ci --prefix desktop
python3 scripts/demo-bench/bench.py --context kind-proctoring-bench run \
  --build-app --report /tmp/proctoring-demo-report
```

The bench creates or uses the named KinD cluster, deploys separate test
services, and port-forwards them only on loopback while the app test runs. A
browser window completes the local Hydra demo sign-in and consent. The test
then opens an admitted session, records deterministic virtual sources, stops,
submits, and waits for server validation. Keep the bench running until it
reports success.

## Verify the result

Review `/tmp/proctoring-demo-report`. Check the two session reports and build
metadata. A successful run records the session IDs, confirms evidence receipts,
and reconciles the local and server manifests. The qualification report notes
explain what the virtual-source run covers and what it does not qualify.

The bench is for a synthetic end-to-end participant flow. For reviewer playback
and annotation behavior, follow [Review a recording](../record/review-recording.md)
with an authorized reviewer token, or run the installed review workflow
referenced by the [installed-app qualification workflow](https://github.com/BelOAI/proctoring/actions/workflows/installed-tauri-e2e.yml) with **demo** enabled and **profile** set to **short**. Confirm both the Linux recovery and review reports show a pass for the same session ID.

## Remove the disposable environment

After saving the report, delete the cluster created for this walkthrough:

```sh
kind delete cluster --name proctoring-bench
```

For non-destructive inspection or cleanup of an existing deployment, use the
[operation guide](../operate/deploy-with-helm.md). Do not delete a shared KinD
cluster unless you created it specifically for this walkthrough.
