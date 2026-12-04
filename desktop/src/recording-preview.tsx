import { useEffect, useState } from "react";
import { engine, type RecordingPreviewFrame } from "./engine";
import type { EffectiveSources } from "./desktop-workflow";
import { useI18n } from "./i18n";
import { Section } from "./participant-views";

const refreshDelay = 420;
const expiryDelay = 1850;

export function RecordingPreview({ recordingId, sources }: { recordingId: string; sources: EffectiveSources }) {
  const { t } = useI18n();
  const [hidden, setHidden] = useState(false);
  const [frames, setFrames] = useState<ReadonlyMap<string, RecordingPreviewFrame>>(new Map());
  const [waiting, setWaiting] = useState(true);

  useEffect(() => {
    if (hidden) return;
    let active = true;
    let timer: number | undefined;
    let expiry: number | undefined;

    function clearFrames() {
      setFrames(new Map());
      setWaiting(false);
    }

    async function refresh() {
      if (!document.hidden) {
        try {
          const next = await engine.recordingPreview(recordingId);
          if (!active) return;
          if (!document.hidden) {
            window.clearTimeout(expiry);
            setFrames(new Map(next.filter(frame =>
              frame.kind === "audio" ? Number.isFinite(frame.level) : frame.image.startsWith("data:image/jpeg;base64,"),
            ).map(frame => [frame.sourceId, frame])));
            if (next.length) setWaiting(false);
            expiry = window.setTimeout(clearFrames, expiryDelay);
          }
        } catch {
          if (active && !document.hidden) clearFrames();
        }
      }
      if (active) timer = window.setTimeout(refresh, refreshDelay);
    }

    function visibilityChanged() {
      window.clearTimeout(expiry);
      if (document.hidden) {
        setFrames(new Map());
      } else {
        setWaiting(true);
        expiry = window.setTimeout(() => setWaiting(false), expiryDelay);
      }
    }

    const initial = window.setTimeout(() => setWaiting(false), expiryDelay);
    document.addEventListener("visibilitychange", visibilityChanged);
    void refresh();
    return () => {
      active = false;
      document.removeEventListener("visibilitychange", visibilityChanged);
      window.clearTimeout(initial);
      window.clearTimeout(timer);
      window.clearTimeout(expiry);
    };
  }, [recordingId, hidden]);

  const video = [...sources.displays, ...sources.cameras];
  const waitingText = waiting ? t("waitingInput") : t("noSignal");
  return <Section title={t("recordingPreview")} action={
    <button type="button" aria-expanded={!hidden} onClick={() => {
      setFrames(new Map());
      setWaiting(true);
      setHidden(value => !value);
    }}>{hidden ? t("showPreview") : t("hidePreview")}</button>
  }>
    {hidden ? <p className="muted preview-hidden">{t("previewHidden")}</p> : <>
      <div className="preview-grid">
        {video.map(source => {
          const frame = frames.get(source.id);
          return <figure key={source.id} className="preview-tile">
            <div className="preview-frame">
              {frame?.kind === "video" ? <img src={frame.image} alt={t("previewFrom", { source: source.label })} />
                : <p>{waitingText}</p>}
            </div>
            <figcaption>{source.label}</figcaption>
          </figure>;
        })}
      </div>
      {sources.microphones.length > 0 && <ul className="microphone-list" aria-label={t("recordedMicrophones")}>
        {sources.microphones.map(source => {
          const frame = frames.get(source.id);
          const level = frame?.kind === "audio" ? Math.max(0, Math.min(1, frame.level)) : null;
          return <li key={source.id}>
            <span className="microphone-label">{source.label}</span>
            {level !== null ? <meter min={0} max={1} value={level} aria-label={t("inputLevel", { source: source.label })} />
              : <small>{waitingText}</small>}
          </li>;
        })}
      </ul>}
    </>}
  </Section>;
}
