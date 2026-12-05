# Release verification

The v0.1.4 release manifest records `virtualized-ci-only` qualification. In hosted CI, the toolkit installs and runs with virtual sources on Windows x64, Linux x64, and Apple Silicon macOS. Evaluate each physical capture device and the permissions on its intended operating system before a rollout.

| Check | What to inspect |
| --- | --- |
| Published installer | OS and architecture, SHA-256, source commit, and build workflow from the [release manifest](downloads.md). |
| Recording and upload | Virtual-source report with source coverage, server-confirmed receipts, and a matching manifest. |
| Deployment | Helm install and migrations with a least-privilege runtime DB login, readiness, and a rehearsed upgrade and restore. |
| Production pilot | Physical capture matrix, network interruptions, storage checksum behavior, LiveKit connection, signing, updates, and documented operational limits. |

The desktop images in these guides come from the Ubuntu 22.04 installed-client Hydra fixture in [CI run 47542347675](https://github.com/BelOAI/proctoring/actions/runs/47542347675). The run used source commit `5885709f05bd0633de09e6b2f27adb131cae0bee`, browser PKCE, disposable PostgreSQL and S3Mock, and generated video and audio. The setup, recovery, and submitted screens show the same offline-then-reconnected session. The release downloads remain pinned to v0.1.4.

For additional qualification, use the [fMP4 report reconciler](https://github.com/BelOAI/proctoring/blob/main/scripts/fmp4_qualification_report.py), [bounded control-plane driver](https://github.com/BelOAI/proctoring/blob/main/scripts/synthetic_control_load.py), and [LiveKit qualifier](https://github.com/BelOAI/proctoring/tree/main/tools/live-view-qualifier) on explicitly configured test infrastructure. Retain the revision, chart and app versions, environment, and report with each result.
