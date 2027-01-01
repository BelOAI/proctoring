# Shared staging qualification

The staging owner approves a dedicated deployment, fault window, load budget
and per-source bitrate profile before accepting a protected `staging`
request. The private controller must verify the requested image and chart
digests, isolate synthetic identities and data, and use synchronized load
generators. Use the actual ingress, one shared API deployment, PostgreSQL
primary and standby, provider storage, LiveKit, validators and analysis
workers. Keep the load generators, fault controls, secrets and raw logs in
the approved environment. Never target a production endpoint.

Prepare 5,000 simultaneous recordings with independent display, camera and
microphone fragments. Start 50 viewers on distinct recorded sessions. Start
the common clock after the last recording has begun and every viewer has
decoded a frame. Maintain two hours of overlap with 30-second fragments.
Renew and reconnect each viewer, decode new frames and release each lease.
During the overlap replace a serving API replica, separately fence the old
database primary and promote the standby, and interrupt a worker with
in-flight claims. Verify durable cursor continuity and single completion
after recovery. Reconcile object IDs, provider checksums, receipt hashes,
manifest hashes and source intervals against authoritative records.

The [viewer tool](../../tools/live-view-qualifier/README.md) supports
allowlisted staging endpoints. Its report alone cannot prove archive
capacity or continuous frame delivery. Retain per-viewer observations and
measure frame gaps independently. The Docker benchmark uses isolated stacks
and stays at its small hosted limits. The lab supplies the multi-host upload
driver, topology controls and observability needed for the shared deployment.

## Lab response

Return the following fields in `measurements`. Use integer Unix milliseconds
for timestamps and integer counts. See [the example](../test_production_measurements.py)
for a complete fixture and [staging.py](staging.py) for validation.

| Field | Source |
| --- | --- |
| `scope`, `deployments`, `real_object_store`, `shared_livekit` | Use `shared-staging`, 1 and two true booleans after verifying the topology. |
| `raw_observations_sha256`, `reconciliation_sha256` | Distinct lowercase digests of the privately retained raw observations and independent reconciliation report. Include topology, approved bitrate profile and release inputs in the archive. |
| `recordings`, `live_viewers`, `fragment_seconds` | Require 5000, 50 and 30 respectively. |
| `latest_recording_start_ms`, `latest_first_frame_ms`, `earliest_recording_end_ms`, `earliest_last_frame_ms` | Take extrema across all generators. The common interval must span at least 7,200,000 ms. |
| `live` | Count distinct viewed sessions in `distinct_recorded_sessions`, `renewed`, `reconnected_with_frames` and `leases_released`. Report `max_frame_gap_ms` across viewers, at most 15,000. |
| `sources` | Include `display`, `camera` and `microphone`. Record `sessions`, `min_windows_per_session`, `objects`, `distinct_objects`, `verified_receipts`, `matched_provider_checksums`, `valid`, approved `target_bps_per_session` and `uploaded_bytes` per source. Count unique bytes from the common two-hour interval and exclude retries. |
| `matched_manifests`, `distinct_manifest_objects`, `missing_or_duplicate_intervals` | Reconcile all 5,000 manifests with at least 3.6 million unique objects and zero missing or duplicate intervals. |
| `phases` | Feed all raw request rows to `summarize_requests(records)` using the benchmark's `phase`, `elapsed_ms` and boolean `unexpected_5xx` fields. Keep all phases. Each must meet p95 ≤250 ms, p99 ≤1,000 ms and unexpected 5xx ≤0.1%. Do not average percentiles or round observations. |
| `queues` | Record `foreground_finished_ms` after the final manifest. For both `validation` and `analysis` report `submitted`, `completed`, `pending`, `failed`, `dead_letter`, `observed_empty_ms` and `drain_ms` since foreground completion. Exercise at least one analysis job per session. Both queues must finish cleanly and validation must drain within 300 seconds. |
| `failover` | For `api_replacement`, `database_promotion` and `worker_restart`, report `interrupted_ms`, `recovered_ms`, `in_flight`, `replacement_serving`, `lost_acknowledgements`, `duplicate_results`, `missing_events`. Require zero loss and duplication. Also record `cursor_resumed`, `old_primary_fenced` and `recovered_jobs` in their respective records. |

The validator checks the authenticated summary. The staging owner retains the
underlying samples and verifies the agreed topology, bitrate targets and
recovery objectives. No provider addresses, tokens or recording bytes belong
in the response.
