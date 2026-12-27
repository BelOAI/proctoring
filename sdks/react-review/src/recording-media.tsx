"use client";

import { useEffect, useRef, useState } from "react";
import { directFragmentLoader } from "./proctoring-hls-object.js";
import { signedRecordingUrl, type RecordingRun } from "./recording-playlist.js";

type Props = {
  run: RecordingRun;
  seekVersion: number;
  video: boolean;
  label: string;
  muted: boolean;
  position: () => number;
  resolve: (objectId: string, force: boolean) => Promise<string>;
  register: (node: HTMLMediaElement | null) => void;
  onReady: (ready: boolean) => void;
  onFailure: (reason: string) => void;
};

// One automatic retry per run and seek. The fragment loader separately
// renews a rejected signed URL once. HLS's own retries stay disabled.
export function RecordingMedia(props: Props) {
  const [attempt, setAttempt] = useState(0);
  const [retrying, setRetrying] = useState(false);
  useEffect(() => {
    if (!retrying) return;
    const timeout = setTimeout(() => { setAttempt(1); setRetrying(false); }, 400);
    return () => clearTimeout(timeout);
  }, [retrying]);
  if (retrying) return null;
  return <Attempt key={attempt} {...props} onFailure={reason => {
    props.onReady(false);
    if (!attempt && (reason === "temporary" || reason === "stalled")) setRetrying(true);
    else props.onFailure(reason);
  }} />;
}

function Attempt({ run, seekVersion, video, label, muted, position, resolve, register, onReady, onFailure }: Props) {
  const [visible, setVisible] = useState(false);
  const element = useRef<HTMLMediaElement | null>(null);
  const latest = useRef({ run, position, resolve, register, onReady, onFailure });
  latest.current = { run, position, resolve, register, onReady, onFailure };
  const ref = useRef((node: HTMLMediaElement | null) => {
    element.current = node;
    latest.current.register(node);
  });

  useEffect(() => {
    const media = element.current;
    if (!media) return;
    let disposed = false;
    let destroy: (() => void) | undefined;
    let alarm: ReturnType<typeof setTimeout> | undefined;
    let failed = false;
    const fail = (reason: string) => {
      if (disposed || failed) return;
      failed = true;
      clearTimeout(alarm);
      media.pause();
      latest.current.onFailure(reason);
    };
    const wait = () => {
      if (disposed || failed || media.ended) return;
      latest.current.onReady(false);
      alarm ??= setTimeout(() => fail("stalled"), 12000);
    };
    const check = () => {
      if (disposed || failed || media.seeking || media.readyState < 2) return;
      const target = Math.max(0, (latest.current.position() - latest.current.run.start) / 1000);
      // loadeddata/seeked means a decoded frame is available, even if
      // canplay (and hence the synchronized clock) is still pending.
      if (Math.abs(media.currentTime - target) > 0.1 && media.paused) {
        if (Number.isFinite(media.duration) && target < media.duration) media.currentTime = target;
        return;
      }
      setVisible(true);
      if (media.readyState >= 3) {
        clearTimeout(alarm);
        alarm = undefined;
        latest.current.onReady(true);
      }
    };
    const decodeError = () => fail("decodeError");
    media.addEventListener("error", decodeError);
    const stalled = () => { if (media.readyState < 3) wait(); };
    const checks = ["loadeddata", "canplay", "seeked", "playing"];
    checks.forEach(event => media.addEventListener(event, check));
    media.addEventListener("waiting", wait);
    media.addEventListener("seeking", wait);
    media.addEventListener("stalled", stalled);
    wait();
    // Keep the signed URL mapping for the lifetime of this manifest. A
    // later grant refresh resolves the same object by its stable ID.
    const ids = new Map(latest.current.run.objects.map(item => [signedRecordingUrl(item.url!), item.object_id]));
    const direct = directFragmentLoader(async (url, force) => {
      const id = ids.get(signedRecordingUrl(url));
      if (!id) throw new Error("Unexpected playlist URL");
      return latest.current.resolve(id, Boolean(force));
    });
    const playlist = URL.createObjectURL(new Blob([latest.current.run.manifest], {
      type: "application/vnd.apple.mpegurl",
    }));
    void import("hls.js").then(({ default: Hls }) => {
      if (disposed) return;
      if (!Hls.isSupported()) {
        fail("unsupported");
        return;
      }
      const hls = new Hls({
        fLoader: direct.FragmentLoader,
        progressive: true,
        preferManagedMediaSource: true,
        lowLatencyMode: false,
        startPosition: Math.max(0, (latest.current.position() - latest.current.run.start) / 1000),
        backBufferLength: 25,
        maxBufferLength: 30,
        maxMaxBufferLength: 60,
        fragLoadPolicy: { default: { ...Hls.DefaultConfig.fragLoadPolicy.default, errorRetry: null, timeoutRetry: null } },
      });
      destroy = () => hls.destroy();
      hls.on(Hls.Events.ERROR, (_event, data) => {
        if (!data.fatal) return;
        const status = data.response?.code;
        fail(data.type !== Hls.ErrorTypes.NETWORK_ERROR ? "decodeError" :
          status && status < 500 && status !== 408 && status !== 429 ? "unavailable" : "temporary");
      });
      hls.loadSource(playlist);
      hls.attachMedia(media);
    }).catch(() => fail("temporary"));
    return () => {
      disposed = true;
      clearTimeout(alarm);
      checks.forEach(event => media.removeEventListener(event, check));
      media.removeEventListener("error", decodeError);
      media.removeEventListener("waiting", wait);
      media.removeEventListener("seeking", wait);
      media.removeEventListener("stalled", stalled);
      media.pause();
      direct.release();
      destroy?.();
      URL.revokeObjectURL(playlist);
    };
  }, [run.id, seekVersion]);

  const props = {
    ref: ref.current,
    muted,
    "aria-label": label,
    preload: "metadata" as const,
    disableRemotePlayback: true,
    style: { opacity: visible ? 1 : 0 },
  };
  return video ? <video {...props} playsInline /> : <audio {...props} />;
}
