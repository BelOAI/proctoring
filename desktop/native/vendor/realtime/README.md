# LiveKit compatibility patches

The desktop and live-view qualifier share these three local library patches.
The published releases require `chrono`, which RustSec identifies as
[unmaintained](https://rustsec.org/advisories/RUSTSEC-2026-0543.html).
The patches use `time` for UTC conversion. They retain the SDK's media,
encryption, signaling and data stream features. These are application-local
libraries with `publish = false`.

## Upstream source

[upstream.json](upstream.json) records each crates.io tarball's SHA-256
and the exact source revision from its `.cargo_vcs_info.json`.

| Published crate | Source | License |
| --- | --- | --- |
| livekit 0.12.1 | [LiveKit](https://github.com/livekit/rust-sdks/tree/d3946c222a6fa9e87912f3fd6264fd9d8c2f19da/livekit) | [Apache 2.0](LIVEKIT-LICENSE), [notice](LIVEKIT-NOTICE) |
| livekit-data-stream 0.3.0 | [LiveKit](https://github.com/livekit/rust-sdks/tree/2811b4be194b091868ed83cca0603842179fed36/livekit-data-stream) | [Apache 2.0](LIVEKIT-LICENSE), [notice](LIVEKIT-NOTICE) |
| pbjson-types 0.9.0 | [InfluxData](https://github.com/influxdata/pbjson/tree/48ee5989564e0ace82ad71b87736d3d1b2e0e1cd/pbjson-types) | [MIT](PBJSON-LICENSE) |

Both binaries include these notices under `--livekit-licenses`. Each package
contains the published library sources, README, normalized Cargo manifest and
applicable build inputs. Standalone examples, integration targets, development
dependencies and nested locks are omitted. The two application workspaces
supply the resolved dependencies.

## Compatibility

* The SDK uses a common Unix millisecond clock for chat, edits and outgoing
  data streams. Incoming byte and text metadata now expose `time::UtcDateTime`.
  The `large-dates` feature preserves the previous representable millisecond
  range. Invalid stream headers retain the SDK's current-time fallback.
* Protobuf timestamps use `time::UtcDateTime` for UTC conversions and preserve
  seconds, nonnegative nanoseconds, the JSON `+00:00` suffix, and fractional
  precision of zero, three, six or nine digits. Values outside the protobuf
  year or nanosecond range are rejected.
* The qualifier's `tests/legacy-timestamps.json` contains literal JSON strings,
  encoded protobuf bytes and stream range boundaries captured from the
  original registry packages in [Actions run 53177845412](https://github.com/BelOAI/proctoring/actions/runs/53177845412).
  The tests also pass both types of stream headers through the real incoming
  stream manager. Neither application resolves the old timestamp library.

## Legacy callers and compiler diagnostics

The adapters in [legacy.rs](livekit/src/legacy.rs) preserve legacy data stream
events, participant identity fallbacks, media encryption configuration, DTX
and simulcast discovery. RPC topics remain private. The SDK and protobuf
assign opposite numbers to the two packet kinds. Map by name so an old
receiver reads the same reliability setting as the selected data channel.

Rust checks each documented use of a deprecated field or event with a local
`#[expect(deprecated)]`. Stale expectations fail the build. The compatibility
job compiles the same adapter file in the viewer integration tests and rejects
any SDK warning in Cargo's JSON output. Keep the SDK's deprecated public APIs
until callers and wire protocols no longer need them.

Unused private callbacks and methods were removed. The audio filter retains
its library handle for the lifetime of its native function pointers.

## Updating the patches

Check upstream releases, including [pbjson's migration](https://github.com/influxdata/pbjson/pull/164),
before updating either consumer. Prefer returning to registry releases as soon as
they support the maintained timestamp implementation. For a required patch
refresh, start from the checksum-verified library files listed above, update the
manifest and notices, and reapply only the relevant compatibility changes. Refresh
both application locks in Actions. Review the exact diff produced by
`tools/live-view-qualifier/verify_livekit.py` in the LiveKit compatibility
workflow. It checks published files against the pinned archives, checks the
dependency and feature changes, and refuses unexpected edits or duplicate
registry copies. The RustSec workflow also audits the original registry versions.
