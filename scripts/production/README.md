# Production qualification and FRA1 rollout

A green hosted build qualifies a candidate for evaluation. Only a reviewed,
signed approval authorizes the manual FRA1 release helper. The workflow does
not deploy, sign client software, or provision infrastructure. Keep the lab
disabled until the environment owners have approved real workloads and costs.

## Configure once

1. Restrict the five GitHub environments below to the protected `main` branch.
   Require independent reviewers, prevent self-review and disable bypass where
   available. Protect workflow and verifier changes through code review.
2. For each lab environment, configure the environment variable `LAB_URL`
   and an environment secret `LAB_TOKEN` with access only to its own domain.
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

| Environment | Reviewer and required resources |
| --- | --- |
| [qualification-workstations](workstations.md) | Desktop QA owner with the physical workstations, real sources and permissions in the matrix |
| [qualification-staging](staging.md) | SRE and capacity owner with isolated infrastructure, backup access and approved traffic generators |
| [qualification-models](models.md) | Model owner with licensed assets, labelled data, approved thresholds and target hardware |
| [qualification-pilot](pilot.md) | Desktop release owner with signed and provisioned installers, trusted feed and recovery builds |
| production-approval | Independent release owner who reviews the exact deployment target, evidence and outstanding risks |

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

1. Dispatch `start` with the candidate JSON and a blank request. Review each
   environment request. Record the candidate fingerprint and the request
   identifier `RUN_ID-RUN_ATTEMPT` shown in the summary. Acceptance is pending
   work. Do not rerun a start to poll for results.
2. After all applicable labs finish, dispatch `collect` with the same inputs
   and original request identifier. A missing, pending, malformed, expired
   or mismatched result blocks approval. Collect again once evidence is ready.
   If inputs change, start a new request.
3. Review the candidate fingerprint, private lab records, dependency findings
   and sanitized summaries before approving the final environment. The
   approval expires after at most 24 hours and never extends evidence past
   seven days. Summary and approval artifacts have seven-day retention.
4. Download `production-approval-RUN-ATTEMPT` from the collection run.
   Keep `approval.json` and `approval.json.sig` together. Set `APPROVAL_FILE`
   to the JSON path and `APPROVAL_PUBLIC_KEY` to the trusted public key.
   Follow the [FRA1 instructions](../../docs/operate/deploy-with-helm.md)
   from a trusted checkout. Both migration and deployment verify the
   signature, time, target, exact chart and values, service digests and
   rendered model pins before changing the cluster.

## Lab API

Each protected job calls `LAB_URL/v1/qualifications/{request}/{domain}`
using bearer authentication and JSON. Redirects are refused. Responses must
arrive within the 60-second connection timeout and fit in 1 MiB. Run long
work asynchronously. Use these four binding fields on every response.

- `repository` must equal `BelOAI/proctoring`.
- `request` must be the original identifier.
- `domain` must equal `workstations`, `staging`, `pilot` or `models`.
- `candidate_sha256` must match the resolved candidate, including publisher
  records. Hash JSON bytes from Python's
  `json.dumps(value, sort_keys=True, separators=(",", ":"), allow_nan=False).encode()`.

An idempotent PUT supplies the binding and `candidate`. Persist the binding
before accepting. Refuse conflicting requests and never start duplicate work.
Return 200 or 202 with the binding and `"status": "accepted"`.

GET must retrieve the original request without starting work. Return a
pending or failure status until complete. For success return 200 with the
binding, `"result": "pass"`, integer Unix seconds in `completed_at` and
`measurements` matching the linked domain contract. Send only the required
measurements. The workflow retains their digest and completion time.
An empty model map skips only model evaluation.
