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
FFmpeg, Python 3, Node.js 22.23.4 or a later 22.x release, and the [desktop native build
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
submits, and waits for server validation. The reviewer then signs in through
Hydra, plays the first session in React Review, and saves a note.

## Verify the result

Open `/tmp/proctoring-demo-report` and inspect the reports.

1. In `upload-after-stop.json`, confirm the evidence was queued before
   storage became available. Verify the local and server manifest checksums
   and object inventories match after uploading.
2. In `review-verification.json`, check that `result` is `pass` and
   `session_id` matches the admission ID in `upload-after-stop.json`.
3. Open `review-annotation.png`. Check that React Review displays playable
   synthetic media and the saved note.
4. Confirm the report records HTTP 403 for a different session and for a
   reviewer grant scoped to a different collection.

Use the [release verification record](../reference/verification.md) to see
what the virtual-source fixture exercises and which environments were tested.

## Remove the disposable environment

After saving the report, delete the cluster created for this walkthrough:

```sh
kind delete cluster --name proctoring-bench
```

For non-destructive inspection or cleanup of an existing deployment, use the
[operation guide](../operate/deploy-with-helm.md). Do not delete a shared KinD
cluster unless you created it specifically for this walkthrough.
