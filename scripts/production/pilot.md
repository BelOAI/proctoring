# Signed desktop pilot

The protected lab must run the pilot on Windows x64, both Mac architectures
and Linux x64. Use the actual signed installers, update feed and approved
recovery packages. Capture each result after launching the installed client.
The hosted Linux fixture exercises a disposable test client and cannot grant
pilot approval.

The protected workflow authenticates the lab report and compares the candidate
commit and signed installer hashes before accepting the measurements.
`pilot.validate(data)` checks consistency within that report. It raises
`ValueError` on a missing platform, a broken provenance link or a failed check.

Use a 40-character lowercase Git commit for `source_sha` and lowercase SHA-256
hex for package, configuration, executable and evidence digests. Both
`installers` and `platforms` have exactly the keys `windows-x64`, `macos-arm64`,
`macos-x64` and `linux-x64`. Each installer value is the digest of the final
signed package. Each platform value contains the following records.

| Record | Measurements |
| --- | --- |
| `build` | Copy `source_sha`, `version`, `sha256` and `base_executable` from the original toolkit build report. |
| `provisioning` | Copy `source_sha`, `version`, `target`, `input_sha256`, `base_executable`, `provisioned_executable` and `configuration` from `repack.json`. Set `unsigned_sha256` to the installer digest in its artifact map. |
| `signing` | Record the signing operation's `input_sha256`, `output_sha256` and public identity fingerprint `signer_sha256`. Require `signature_verified` and, on macOS, `notarization_verified`. |
| `clean_install` | Record `package_sha256`, `version`, `configuration` and the running client's `executable_sha256`. Require `fresh_profile`, `os_trusted` and `launched`. |
| `update` | Record `feed_sha256`, `key_sha256`, approved `package_sha256`, actual `download_sha256`, `from_version`, `restarted_version`, `configuration` and `executable_sha256`. Require `trusted_feed`, `signature_verified`, `restarted`, `foreign_signature_rejected`, `altered_payload_rejected`, `substituted_version_rejected` and `downgrade_rejected`. |
| `rollback` | Record `mode`, `from_version`, `approved_version`, `restarted_version`, `approved_sha256`, `installed_sha256` and `configuration`. Require `signature_verified`, `os_trusted`, `restarted` and `schema_compatible`. |

Use JSON booleans for checks and numeric `major.minor.patch` strings for
versions. Keep pending uploads paused. Record a positive integer
`update.queued_segments` and the digest of the ordered pending object IDs,
sizes and verified content hashes as `update.queue_before_sha256`. Read the
journal and media again after each restart. Record the equivalent digest
as `queue_after_sha256` under both `update` and `rollback`.

Use `trusted_installer` for an explicitly approved earlier installer or
`forward_recovery` for a newer signed recovery build. Automatic downgrades
must stay disabled in either case. Never include credentials, signing keys
or recording bytes in the report. [Synthetic examples](test_pilot.py)
exercise only the validator.
