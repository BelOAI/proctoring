# Proctoring Toolkit

Self-hosted proctoring for assessments and other supervised sessions. Deploy the
API to Kubernetes, configure the participant desktop app for your identity
provider, and review recorded evidence in your own platform. The toolkit
includes a Rust API, a Tauri desktop recorder, TypeScript and Python SDKs, and
React components for synchronized evidence review.

[Read the documentation](https://beloai.github.io/proctoring/)

## Run your first session

1. [Deploy the Helm release](docs/deploying.md#kubernetes-quickstart). Connect
   PostgreSQL, S3-compatible storage, an OpenID Connect (OIDC) provider, and
   LiveKit. Verify access to the API over HTTPS.
2. [Configure and install the desktop app](desktop/README.md#connect-to-your-deployment).
   Give a test participant access to one recording and sign in through the
   system browser.
3. [Record, submit, and review a test session](docs/deploying.md#verify-a-recording).
   Confirm storage receipts, the completed manifest, and playback with an
   authorized reviewer account.

## Integrate your platform

Your platform owns identity, eligibility, consent, reviewer assignments, and
review decisions. The toolkit manages admitted sessions, local capture and
recovery, direct evidence uploads, playback access, and retention. It accepts
signed access tokens from your identity provider and uses a scoped session
credential for admitted participant operations.

- [Custom platform integration](docs/platform-integration.md) and
  [OIDC entitlement reference](docs/oidc-claims.md)
- [HTTP API](docs/openapi.yaml), [TypeScript SDK](sdks/typescript/README.md),
  [Python SDK](sdks/python/README.md), and [React review](sdks/react-review/README.md)
- [Architecture](docs/architecture.md), [live viewing](docs/live-view-leases.md),
  [evidence integrity](docs/evidence-integrity.md), and
  [stored media validation](docs/media-validation.md)

## Develop and operate

- [Desktop development](desktop/README.md#development) and
  [deployment operations](docs/deploying.md#deployment-reference)
- [Current downloads and compatibility](docs/releases.md) and [release publishing](docs/releasing.md)
- [Qualification matrix](docs/qualification.md), including the evidence
  available for virtual sources, physical devices, and deployment readiness

The root Rust workspace in `crates/` and `services/` declares Rust 1.85 or
newer. Run `cargo check --workspace --locked` to check the server and shared
crates. The analysis worker also needs libav development libraries. See the
[worker setup](services/analysis-worker/README.md#run) and
[desktop prerequisites](desktop/README.md#build-and-install).
