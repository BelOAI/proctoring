import { useLayoutEffect, useRef, type CSSProperties, type ReactNode } from "react";
import { useI18n, type Message } from "./i18n";
import type { GazeCalibrationStatus } from "./engine";

function Modal({ children, title, className, onEscape }: {
  children: ReactNode; title: string; className?: string; onEscape: () => void;
}) {
  const dialog = useRef<HTMLDialogElement>(null);
  useLayoutEffect(() => {
    const element = dialog.current!;
    const opener = document.activeElement;
    element.showModal();
    return () => {
      element.close();
      if (opener instanceof HTMLElement && opener.isConnected && !opener.matches(":disabled")) opener.focus();
      else document.querySelector<HTMLElement>(".view-title")?.focus();
    };
  }, []);
  return <dialog ref={dialog} aria-labelledby={title} className={className} onCancel={event => {
    event.preventDefault();
    onEscape();
  }} onKeyDown={event => {
    if (event.key !== "Tab") return;
    const controls = event.currentTarget.querySelectorAll("button:not(:disabled)");
    const first = controls[0] as HTMLButtonElement | undefined;
    const last = controls[controls.length - 1] as HTMLButtonElement | undefined;
    const edge = event.shiftKey ? first : last;
    if (document.activeElement === edge) {
      event.preventDefault();
      (event.shiftKey ? last : first)?.focus();
    }
  }}>{children}</dialog>;
}

export type Confirmation = {
  title: Message;
  detail: Message;
  confirm: Message;
  cancel?: Message;
  caution?: boolean;
  execute: () => void;
};

export function ConfirmDialog({ confirmation, dismiss }: {
  confirmation: Confirmation; dismiss: () => void;
}) {
  const { t, render } = useI18n();
  return <Modal title="confirm-title" className="confirm-dialog" onEscape={dismiss}>
    <h2 id="confirm-title">{render(confirmation.title)}</h2>
    <p>{render(confirmation.detail)}</p>
    <div className="actions">
      <button type="button" autoFocus onClick={dismiss}>{confirmation.cancel ? render(confirmation.cancel) : t("cancel")}</button>
      <button type="button" className={confirmation.caution ? "danger" : "primary"} onClick={() => {
        dismiss();
        confirmation.execute();
      }}>{render(confirmation.confirm)}</button>
    </div>
  </Modal>;
}

const targets = ["top_left", "top_center", "top_right", "middle_left", "center", "middle_right", "bottom_left", "bottom_center", "bottom_right"];

const targetNames = ["lookTopLeft", "lookTopCenter", "lookTopRight",
  "lookMiddleLeft", "lookCenter", "lookMiddleRight", "lookBottomLeft", "lookBottomCenter", "lookBottomRight"] as const;

function targetStyle(index: number): CSSProperties {
  const distance = ["5%", "50%", "95%"];
  return { left: distance[index % 3], top: distance[Math.floor(index / 3)] };
}

export function CalibrationDialog({ status, busy, error, close }: {
  status: GazeCalibrationStatus; busy: boolean; error?: Message; close: () => void;
}) {
  const { t, render } = useI18n();
  const saved = status.state === "calibrated";
  const calibrating = status.state === "calibrating";
  const index = targets.indexOf(status.nextTarget ?? "");
  return <Modal title="calibration-title" className="calibration-dialog" onEscape={close}>
    <div className={`calibration-copy ${index >= 0 && index < 3 ? "at-bottom" : ""} ${index === 0 || index === 3 || index === 6 ? "at-right" : ""}`}>
      <h2 id="calibration-title">{saved ? t("calibrationSaved") : calibrating ? t("lookAtTarget") : t("calibrationUnavailable")}</h2>
      {!saved && <p>{t(calibrating ? "calibrationInstructions" : "gazeUnavailableHelp")}</p>}
      <p>{t("calibrationProgress", { completed: status.completedTargets, total: status.totalTargets })}</p>
      {index >= 0 && <p>{t("calibrationSamples", {
        completed: status.samplesPerTarget[index] ?? 0, total: status.requiredSamplesPerTarget,
      })}</p>}
      {error && <p role="alert" className="error-text">{render(error)}</p>}
      <button type="button" autoFocus className={saved ? "primary" : ""} disabled={busy} onClick={close}>
        {busy ? t("closingCalibration") : saved ? t("returnToRecording") : t("cancelCalibration")}
      </button>
    </div>
    {calibrating && index >= 0 && <div className="calibration-target" style={targetStyle(index)} aria-label={t(targetNames[index])} />}
  </Modal>;
}
