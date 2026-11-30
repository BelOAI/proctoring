# Proctoring Toolkit changes

This is upstream `windows-capture` 2.0.1, distributed under the included MIT
license. The only local behavior change replaces unbounded frame/audio
`std::sync::mpsc` channels with bounded `sync_channel`s. Video is limited to
two queued frames and audio to eight queued packets per encoder. The sending
thread may block when an encoder falls behind; the Toolkit calls encoder send
methods only from its dedicated recording worker, while native acquisition
continues through a bounded four-packet queue and records overflow as capture
coverage gaps.

The bounded queues apply to both file and stream encoder constructors. Changes
must preserve the upstream MIT notice and should be rebased against a reviewed
upstream release before upgrading.
