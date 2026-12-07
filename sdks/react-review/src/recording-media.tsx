"use client";

import { useEffect, useRef } from "react";
import { directFragmentLoader } from "./proctoring-hls-object.js";
import { recordingPlaylist, type RecordingRun } from "./recording-playlist.js";

export function RecordingMedia({ run, seekVersion, video, label, muted, position, resolve, register, onReady, onFailure }: {
  run: RecordingRun;
  seekVersion: number;
  video: boolean;
  label: string;
  muted: boolean;
  position: () => number;
  resolve: (objectId: string, force: boolean) => Promise<string>;
  register: (node: HTMLMediaElement | null) => void;
  onReady: (ready: boolean) => void;
  onFailure: (unsupported: boolean) => void;
}) {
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
    const direct = directFragmentLoader((url, force) =>
      latest.current.resolve(decodeURIComponent(new URL(url).pathname.slice(1)), Boolean(force)));
    const playlist = URL.createObjectURL(new Blob([recordingPlaylist(latest.current.run)], {
      type: "application/vnd.apple.mpegurl",
    }));
    latest.current.onReady(false);
    void import("hls.js").then(({ default: Hls }) => {
      if (disposed) return;
      if (!Hls.isSupported()) {
        latest.current.onFailure(true);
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
        if (!disposed && data.fatal) latest.current.onFailure(false);
      });
      hls.loadSource(playlist);
      hls.attachMedia(media);
    }).catch(() => { if (!disposed) latest.current.onFailure(false); });
    return () => {
      disposed = true;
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
    onCanPlay: () => latest.current.onReady(true),
    onWaiting: () => latest.current.onReady(false),
    onStalled: () => {
      if ((element.current?.readyState ?? 0) < 3) latest.current.onReady(false);
    },
  };
  return video ? <video {...props} playsInline /> : <audio {...props} />;
}
