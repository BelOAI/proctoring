# Native input activity and process risk

`proctoring-analysis-runtime::activity` contains two privacy-bounded analysis
cores. It does not install operating-system hooks, enumerate processes itself,
or define contest rules. A platform adapter must collect permitted signals,
report permission failures, and pass only the documented inputs.

## Input activity

The accumulator accepts only four signal kinds: key press, pointer move,
pointer click, and scroll. It has no fields for key values, text, pointer
coordinates, window titles, or focused content. It emits fixed windows of
counts, caps each window at 100,000 events, and records overload as a partial
window. A missing timer heartbeat or a permission/hook error is an explicit
unavailable interval, never a quiet interval. Missed windows are coalesced into
one bounded unavailable interval.

Platform integration must call the window timer independently of signal
callbacks. It must use native permission/privacy APIs and stop collection when
the participant or operating system denies access. The core retains no event
history after a window is emitted.

## Process risk

The evaluator receives executable basenames and an explicit host-supplied
policy version. Policies contain exact, case-insensitive executable matches
with stable rule IDs; there are no globs, command-line arguments, paths, window
titles, Chromium assumptions, or built-in olympiad restrictions. A no-match
result means only that the supplied policy did not match the supplied snapshot;
it does not claim the machine is safe. Output uses the `process:local` source
and snapshot timestamp, includes basenames only for policy matches, and carries
the policy version for review provenance.

The input policy and snapshot are bounded: 128 rules, 2,048 executable-name
entries per policy, and 4,096 processes per snapshot. A clipped snapshot or
match list is `partial`; a failed or permission-denied native enumeration must
be reported as `unavailable` by the adapter.

The participant entitlement may carry `process_risk_policy` together with the
`analysis:process-risk` scope. The server validates and persists this policy
at admission, returns the immutable value with the admission response, and
exposes it only through the admitted session's capability endpoint.
The compact policy JSON is capped at 2,048 bytes so supported OS credential
stores can cache it with the admitted session through later OIDC or API
outages. Windows, macOS, and Linux adapters use that cached value when
available; if it is missing, they attempt a session-credential capability
fetch before capture. A missing policy or unavailable endpoint emits an
explicit unavailable observation and never creates default rules. The policy
selects a 30–3,600 second sampling interval and exact basenames. The process
worker runs away from capture and UI threads and persists only matching names
and rule IDs; unmatched names are discarded.

## Qualification status

Synthetic tests cover aggregation, rollover, missing heartbeat, policy
validation, exact matching, output minimization, and bounds. A Windows native
crate provides count-only low-level keyboard/mouse hooks and bounded Toolhelp
process snapshots. Input count windows are connected to Windows recording and
written as durable session events; hook startup or timer failure produces
repeated unavailable intervals. Process observations preserve known policy
matches and mark a capped snapshot `partial`. The Windows recording worker
fetches the session-bound host policy, periodically enumerates bounded process
basenames, applies exact matching, and writes `analysis.process_risk` events;
without a policy it records an unavailable state. The Linux native crate reads
at most 4,096 `/proc/<pid>/comm` values per snapshot, discards PIDs immediately,
deduplicates names, and records only policy matches. Unreadable process entries,
the process-count cap, or possible 15-byte `comm` truncation mark the result
`partial`; no paths or command lines are read. The Linux recorder uses the
same admitted policy and cadence as Windows and persists `analysis.process_risk`
or explicit unavailable events. The Linux native crate also provides
count-only input via the X11 RECORD extension and writes count windows to the
recording journal. It refuses Wayland/XWayland and marks input unavailable
when the X server lacks RECORD. The macOS native package uses a listen-only
Core Graphics event tap after checking existing Input Monitoring permission;
it does not request permission, read event fields, or retain event objects.
It reduces events to count-only five-second windows and emits explicit
unavailable windows when access or tap creation fails. The Tauri Mac recorder
persists those windows as session events. The macOS process adapter uses the
public AppKit `NSWorkspace.runningApplications` API and keeps only executable
basenames. It caps snapshots at 512 applications and marks every successful
observation `partial` because this API omits background and non-GUI processes;
missing executable basenames and the cap are also reflected in the partial
reason. Failed enumeration is `unavailable`. This does not provide full process
inventory parity with Linux or Windows. No PIDs, paths, arguments, titles, or
unmatched names are persisted. Linux, macOS, and Windows hooks and process
snapshots still need packaged hardware/desktop qualification. The host must supply and approve its process policy
before enabling risk checks. Linux native tests and Linux Tauri compilation
have not run on this macOS build host; CI and packaged cadence, denial, outage,
and privacy qualification remain outstanding.
