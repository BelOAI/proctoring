# Production detector qualification

The deployment owner lists every enabled detector and the SHA-256 of its
exact model bytes in `enabled_models`. An empty map skips this domain only
when all production detectors are disabled. The hosted native tests use
synthetic inputs. They exercise execution and rejection of missing, damaged
and incompatible files, and provide no evidence of production accuracy.

## Before starting

1. Have the model owner approve the model's provenance, licence and intended
   use, the target hardware and runtime, the labelled dataset, the scoring
   rule and resource limits. Keep the approval record and raw assets in the
   private lab. Assign stable identifiers such as `speech-overlap` and
   `linux-x64-cpu`. Use letters, digits, underscores, dots or hyphens, start
   with a letter or digit, and stay within 100 characters.
2. Build the approved `profiles` object described below. Pin
   `model_profile_sha256` in the candidate **before** collecting results.
   For JSON digests use
   `hashlib.sha256(json.dumps(value, sort_keys=True, separators=(",", ":"), allow_nan=False).encode()).hexdigest()`.
   Use lowercase SHA-256 hex throughout. Hash files over the original bytes.
3. Configure the protected `qualification-models` environment with required
   reviewers, main-only deployment, an HTTPS `LAB_URL` variable and a scoped
   `LAB_TOKEN` secret. Connect the lab to the [protected workflow](README.md).
   Use `start` and then `collect` with the same candidate and request ID.
   The lab must verify every file digest and run the candidate on each approved
   target. Missing assets, expired approvals or missing results block approval.

## Lab response

Inside the lab response's `measurements`, send `enabled_models`, `profiles`
and `measurements` keyed by the exact same detector identifiers. Each profile
and corresponding result contains `model_sha256`, `version`, `approval_sha256`
and a `targets` map keyed by deployment target. Set `usage_approved` to true
in the approved profile. Use the same version and approval record in results.

| Per-target evidence | Approved profile | Measured result |
| --- | --- | --- |
| Compatibility | `compatibility_approved: true` | `compatible: true` after successful load and inference |
| Identity | `hardware_sha256`, `runtime_sha256`, `labels_sha256`, `metric` | Matching digests of the hardware specification, runtime manifest and labelled case list, and the same metric identifier |
| Quality | `min_quality` and integer `case_count` | `cases` array with one entry per approved case |
| Resources | `max_peak_rss_mib`, `max_p95_cpu_percent`, `max_p95_latency_ms` | `peak_rss_mib`, `p95_cpu_percent`, `p95_latency_ms`, `resource_samples_sha256` |

For each case, hash a private JSON record containing the input digest and its
approved annotation as `case_sha256`. Compute `labels_sha256` from the sorted
JSON array of those case digests. Report each case digest, its
`output_sha256` and its numeric `score` in [0, 1]. The validator rejects
duplicate or substituted cases and compares the arithmetic mean to the
approved minimum. Choose a metric with higher scores for better outcomes.

Use positive numeric limits and measurements. Normalize CPU consumption to
the whole machine (100% maximum). Bind the raw samples with their digest.
Retain samples, labels, media and detector output privately for review. Send
only hashes, identifiers and aggregate or per-case numeric results. The
[fixture](test_models.py) illustrates the report shape with synthetic data.
