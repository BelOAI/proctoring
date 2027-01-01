# Production qualification and FRA1 rollout

A green hosted build qualifies a candidate for evaluation. Only a signed approval authorizes the manual FRA1 release helper. The workflow does
not deploy, sign client software, or provision infrastructure. Keep the lab
disabled until the environment owners have approved real workloads and costs.

## Inspect readiness

**Production readiness inventory** runs after trusted main CI and publication
workflows, weekly and on demand. It reports admin enforcement, environment
policies, lab enablement, publication records and the full and server-only CI
evidence for the current main commit. Download `readiness-RUN-ATTEMPT` for
the three JSON reports. A successful inventory can report missing controls.
Missing production evidence blocks rollout only. The inventory reads no lab credentials. After successful main push CI or manual dispatch, the workflow checks admission
to all five environments after confirming their policies. The staging probe
uses main's test images and emits a functional report. Probes never sign
approvals or contact private labs.

When verified publication records exist, weekly, manual and post-publication
runs also check the latest recorded service distribution and available desktop
inputs in parallel. A newer server-only release retains the desktop inputs
from the full release. A missing record is reported separately. Publications
that predate these records cannot qualify through this workflow.

## Configure once

1. Limit each environment to a single custom `main` branch rule, disable
   admin bypass and leave manual reviewer and timer gates off. Keep the
   `proctoring-ci` check enforced for administrators. The workflow checks
   its own identity, current protected main SHA, latest main push CI
   attempt and required job before lab access and again before signing.
   Policy decisions run in Actions on trusted main. Anyone who can change
   workflows on main is within this trust boundary. Protect that access.
2. For workstations, pilot and any enabled models, set the environment
   variable `LAB_URL` and a separate scoped environment secret `LAB_TOKEN`.
   Hosted staging needs neither.
   Use a dedicated HTTPS adapter reachable from hosted Ubuntu runners.
   It must authenticate requests, allow only approved targets, match the
   supplied artifact pins against locally trusted records and enforce budgets.
   Keep raw recordings, personal data, labels, infrastructure credentials,
   client signing keys and deployment access inside the private environment.
   The repository contains the client and measurement validators. Operators
   must supply the adapter, workloads, equipment and private records.
3. Generate a dedicated EC P-256 approval key under the release owner's control.
   Store the private PEM only as `APPROVAL_KEY_PEM` in `production-approval`
   and distribute the corresponding public key to FRA1 independently, using
   a trusted read-only file. Never trust a key from a downloaded artifact.
   To revoke approvals, rotate the pinned key and the signing secret.
4. Set the repository variable `PRODUCTION_LAB_READY=true` only after reviewing
   these controls. Remove it to stop new requests. An existing signed approval
   remains valid until expiry or key rotation.

| Environment | Required resources |
| --- | --- |
| [qualification-workstations](workstations.md) | Desktop QA owner with the physical workstations, real sources and permissions in the matrix |
| [qualification-staging](staging.md) | Disposable GitHub-hosted Linux runner with access to pinned GitHub Packages images |
| [qualification-models](models.md) | Model owner with licensed assets, labelled data, approved thresholds and target hardware |
| [qualification-pilot](pilot.md) | Desktop release owner with signed and provisioned installers, trusted feed and recovery builds |
| production-approval | Dedicated signing key after automatic verification of the target, environment controls and all applicable evidence |

## Pin a deployment

Use successful publication run IDs from this repository. A full release may
supply both IDs. A server-only release needs a separate full desktop run.
The workflow checks the publisher, attempt and archive digest of each
`publication-RUN-ATTEMPT` artifact and retrieves the chart SHA-256, service
image references and seven public provisioning inputs. If the records have
expired or an earlier release lacks them, use a newly verified publication.

Use **Protected production qualification** on `main`. The following example
uses placeholders. All workflow inputs and approval metadata must be safe to
publish. Never paste private configuration or credentials into Actions.

```json
{
  "server_run": 123,
  "desktop_run": 122,
  "context": "approved-context",
  "namespace": "proctoring",
  "release": "proctoring",
  "values_sha256": "<hash of exact private values file bytes>",
  "installers": {
    "windows-x64": "<signed package hash>",
    "macos-arm64": "<signed package hash>",
    "macos-x64": "<signed package hash>",
    "linux-x64": "<signed package hash>"
  },
  "enabled_models": {}
}
```

Use lowercase 64-character SHA-256 hex. Include every enabled detector
in `enabled_models` with its model file hash, using `whisper` and
`speech-overlap` for the corresponding chart models. When nonempty, also
supply `model_profile_sha256` as described in [models.md](models.md).
The lab must independently check enabled detectors, including settings
provided by external secrets. The local verifier can only inspect rendered
configuration and file pins.

## Request and collect

Run `preflight` with the candidate and a blank request to verify public inputs
without lab access. The same checks run on `start` and `collect`. They verify
the release tag, the bytes of all seven provisioning assets, the published
chart digest and rendered images, and the source and current Trivy results
of all three pinned service images. Any high or critical finding blocks
qualification, including findings without an available fix.

1. Dispatch `start` with the candidate JSON and a blank request.
   Record the fingerprint and `RUN_ID-RUN_ATTEMPT`. The workflow starts the
   applicable labs in parallel and binds the hosted check to this request.
2. After a successful start, **Collect successful qualification starts**
   verifies the public pins and the original receipts on the same main
   revision. It dispatches `collect` with the original request identifier.
   Each lab polls explicit pending responses for up to 270 minutes.
   The staging job runs the [short hosted check](staging.md) on the exact
   published service images. No capacity or external staging report is needed.
3. Missing, expired or mismatched results block signing. If a lab needs
   longer, dispatch `collect` again with the original inputs and identifier.
   A new policy, changed pins or a rerun of the start requires a fresh request.
   The automated approval expires after at most 24 hours and never extends
   evidence past seven days. Artifacts have seven-day retention.
4. Download `production-approval-RUN-ATTEMPT` from the collection run.
   Keep `approval.json` and `approval.json.sig` together. Set `APPROVAL_FILE`
   to the JSON path and `APPROVAL_PUBLIC_KEY` to the trusted public key.
   Follow the [FRA1 instructions](../../docs/operate/deploy-with-helm.md)
   from a trusted checkout. Both migration and deployment verify the
   signature, time, target, exact chart and values, service digests and
   rendered model pins before changing the cluster. Use a fresh
   `fra1-production-v3` approval. Earlier approvals lack the hosted evidence and cannot be reused.

## Lab API

Each external lab job calls `LAB_URL/v1/qualifications/{request}/{domain}`
using bearer authentication. Return `Content-Type: application/json` and
only the fields specified here. Duplicate keys and redirects are refused. Responses must
arrive within the 60-second connection timeout and fit in 1 MiB. Run long
work asynchronously. Use these four binding fields on every response.

- `repository` must equal `BelOAI/proctoring`.
- `request` must be the original identifier.
- `domain` must equal `workstations`, `pilot` or `models`.
- `candidate_sha256` must match the resolved candidate, including publisher
  records. Hash JSON bytes from Python's
  `json.dumps(value, sort_keys=True, separators=(",", ":"), allow_nan=False).encode()`.

An idempotent PUT supplies the binding and `candidate`. Persist the binding
before accepting. Refuse conflicting requests and never start duplicate work.
Return 200 or 202 with the binding and `"status": "accepted"`.

GET must retrieve the original request without starting work. Return
202 with the binding and `"status": "pending"` while work is in progress.
Only this response is retried. Return an error for failures. Workstation measurements must fit inside the request and completion interval.
For success return 200 with the
binding, `"result": "pass"`, integer Unix seconds in `completed_at` and
`measurements` matching the linked domain contract. Send only the required
measurements. The workflow retains their digest and completion time.
An empty model map skips only model evaluation.
