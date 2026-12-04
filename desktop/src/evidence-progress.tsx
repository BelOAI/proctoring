import type { LocalSession, UploadStatus } from "./engine";
import { deadlinePassed } from "./desktop-workflow";

import { msg, pluralMessage, reasonMessage, useI18n, type Failure } from "./i18n";

export function EvidenceProgress({ session, upload, compact = false, error = null }: {
  session: LocalSession; upload: UploadStatus | null; compact?: boolean; error?: Failure | null;
}) {
  const { t, number, render, date } = useI18n();

  function size(bytes: number) {
    if (bytes < 1_000) return t("bytes", { count: bytes });
    if (bytes < 1_000_000) return t("kilobytes", { count: bytes / 1_000 });
    if (bytes < 1_000_000_000) return t("megabytes", { count: number(bytes / 1_000_000, 1) });
    return t("gigabytes", { count: number(bytes / 1_000_000_000, 2) });
  }

  function duration(seconds: number) {
    if (seconds < 1) return t("lessThanSecond");
    if (seconds < 60) return t("seconds", { count: Math.ceil(seconds) });
    if (seconds < 3600) return t("minutes", { count: Math.ceil(seconds / 60) });
    return t("hours", { count: number(seconds / 3600, 1) });
  }

  const complete = session.status === "completed";
  const expired = !complete && deadlinePassed(session.uploadDeadline);
  const sending = !expired && Boolean(upload?.sendingSegments);
  const active = !expired && Boolean(upload?.activeSegments);
  const bytesPerSecond = sending ? upload?.bytesPerSecond ?? 0 : 0;
  const remaining = upload && Math.max(0, upload.pendingBytes - upload.transferredBytes);
  const confirmed = upload?.confirmedBytes ?? session.confirmedSegments;
  const total = upload ? upload.pendingBytes + upload.confirmedBytes : session.pendingSegments + confirmed;
  const submission = !expired && !complete && upload?.submissionRequested;
  const uploadError = session.pendingSegments > 0 && !expired ? session.lastUploadError : null;
  const nextRetry = !active && upload?.nextRetryAt && upload.nextRetryAt > Date.now() / 1000
    ? duration(upload.nextRetryAt - Date.now() / 1000) : null;
  const phase = complete ? t("submissionConfirmed")
    : expired ? t("uploadDeadlinePassed")
    : sending ? t("uploading")
    : active ? upload?.transferredBytes ? t("checkingUpload") : t("preparingUpload")
    : session.pendingSegments > 0 ? nextRetry ? t("waitingToRetry") : t("uploadsQueued")
    : submission ? t("waitingReceipt")
    : compact && !total ? t("waitingSegment")
    : t("uploadsConfirmed");

  return <div className={compact ? "evidence-progress evidence-compact" : "evidence-progress"}>
    <p className="evidence-phase" role="status">{phase}</p>
    {total > 0 && <progress max={total} value={confirmed} aria-label={t("confirmedEvidence")} />}
    <dl className="evidence-counts">
      <div><dt>{t("confirmed")}</dt><dd>{upload ? size(confirmed) : number(confirmed)}</dd></div>
      {!complete && <div><dt>{expired ? t("expired") : t("pending")}</dt>
        <dd>{upload ? size(upload.pendingBytes) : number(session.pendingSegments)}</dd></div>}
      {!compact && sending && upload && upload.transferredBytes > 0 &&
        <div><dt>{t("transferring")}</dt><dd>{size(upload.transferredBytes)}</dd></div>}
      {bytesPerSecond > 0 && <div><dt>{t("speed")}</dt><dd>{t("perSecond", { size: size(bytesPerSecond) })}</dd></div>}
      {bytesPerSecond > 0 && remaining !== null && remaining > 0 && <div>
        <dt>{compact ? t("queueEta") : t("estimatedUploadTime")}</dt><dd>{duration(remaining / bytesPerSecond)}</dd></div>}
    </dl>
    {!compact && !complete && session.uploadDeadline > 0 && <p className="muted">{t("uploadCloses", { date: date(session.uploadDeadline) })}</p>}
    {!compact && !complete && bytesPerSecond > 0 && <p className="muted">{t("uploadEstimate")}</p>}
    {uploadError && <p className="notice error">{render(reasonMessage(session.lastUploadReason, msg("uploadFailed")))} {nextRetry && t("nextRetry", { duration: nextRetry })}</p>}
    {expired && session.pendingSegments > 0 && <p className="notice">{t("pendingEvidenceLocal")}</p>}
    {upload?.submissionError && !complete && <p className="notice error">{render(reasonMessage(upload.submissionErrorReason, msg("submissionFailed")))}</p>}
    {error && <p className="notice error">{t("uploadRefreshFailed")}</p>}
    {!compact && session.interruptedSegments > 0 && <p className="muted">{render(pluralMessage("interrupted", session.interruptedSegments))}</p>}
  </div>;
}
