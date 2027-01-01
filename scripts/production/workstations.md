# Physical workstation qualification

The desktop lab owner approves this environment and assigns an operator for
interactive permission prompts. Connect the private lab controller to the
protected `workstations` workflow. Only the controller needs access to device
accounts, the identity provider, lab storage and managed SSH. Keep them out of
pull requests. Run the exact signed packages in the request on Windows x64,
Apple Silicon and Intel Macs, and Linux x64 in separate X11 and Wayland
sessions. Use a dedicated workstation with four CPU cores and 8 GiB RAM for
each measured run. Verify package hashes on the devices.

Use physical displays, camera, microphone and system audio. Record a common
visible and audible timing reference. On every platform exercise real sign-in,
denied and granted permissions, unplug and recovery, sleep and resume, disk
pressure, upload interruption and playback. Have the operator confirm each
prompt. Reconcile every receipt, checksum and manifest, including the explicit
gaps caused by the exercises. On Linux use the [managed setup](../../deploy/linux/README.md)
to verify pre-login rejection, SSH start, stop and submission, logout,
cold boot, account isolation and credential renewal. Test under the intended
login policy with an unlocked keyring. Run disruptive exercises separately
from the two sustained captures.

## Lab response

Return `measurements.installers` with lowercase SHA-256 digests keyed by
`windows-x64`, `macos-arm64`, `macos-x64` and `linux-x64`. The keys of
`measurements.platforms` are the first three, plus `linux-x11` and
`linux-wayland`. Each platform record contains the following.

- `package_sha256` must match the corresponding installer. Both Linux sessions
  use the same package. `evidence_sha256` identifies that platform's unique
  private archive of measurements, prompt confirmations and checksums.
- Record `cores`, `ram_gib` and `physical_devices`. Use JSON booleans for
  each outcome named in `EXERCISES` and, for Linux, `MANAGED` in
  [workstations.py](workstations.py).
- Supply `two_displays` for four hours and `four_displays` for two hours.
  Each record includes `duration_seconds`, `displays`, `width` 1920,
  `height` 1080, `camera`, `microphone`, `system_audio` and
  `whole_process_tree`. System audio is required for the four-display run.
- Measure all client processes together. The lab can pass one row per second
  to `sample_minutes(samples)` with zero-based `second`, total CPU seconds
  consumed in that interval as `cpu_seconds` and simultaneous peak combined
  RSS as `peak_rss_bytes`. Merge the two returned arrays into the run.
  A complete 60-second window has 240 CPU seconds of machine capacity.
  Require p95 `cpu_percent` at most 10 and every peak at most 512 MiB.
  Record `live` and `finalization` phases separately with `duration_ms`,
  `peak_rss_bytes` and `cpu_percent`.
- For `absolute_drift_ms`, report one maximum absolute cross-source skew
  per 30-second recording window. Require at most 100 ms for two displays
  and p95 at most 150 ms for four. Include counts for `objects`,
  `verified_receipts`, `manifest_objects`, `checksum_mismatches` and
  `unexplained_gap_ms`.
- Repeat machine pressure at least twice during each run. For each entry
  in `pressure_cycles` record session-relative millisecond timestamps
  `pressure_ms`, `pause_ms`, `healthy_ms`, `lightweight_ms`, `camera_ms`,
  `screen_ms`, `fresh_output_ms` and the count `starts_while_paused`.
  Suspend within one 500 ms sample. Allow no new detector work while paused.
  Resume after 5, 10 and 15 seconds of uninterrupted headroom. Verify a
  newly sampled detector result after recovery. A capacity event alone is
  insufficient.

Keep device identifiers, recordings and operator details in the private
archive. [Example measurements and negative tests](../test_production_measurements.py)
show the expected object shape. Synthetic fixtures cannot supply lab evidence.
