import { useId, useLayoutEffect, useRef, type ReactNode } from "react";
import type { AuthorizationStatus, LocalSession, LiveMediaSource, PolicyStatus, ReviewerLiveStatus } from "./engine";
import { deviceDisplayName, type Devices, type Device, type Setup } from "./desktop-workflow";
import { msg, reasonMessage, useI18n, type Failure, type Message, type MessageId } from "./i18n";
import type { Notice } from "./workflow-state";
import appIcon from "../src-tauri/icons/128x128.png";

export function Feedback({ notice }: { notice?: Notice }) {
  const { render } = useI18n();
  const content = notice?.message && render(notice.message);
  return notice?.error ? <p className="notice error" role="alert">{content}</p>
    : <div className="feedback" role="status">{content}</div>;
}

export function Section({ title, description, action, children }: {
  title: string; description?: string; action?: ReactNode; children: ReactNode;
}) {
  return <section className="section">
    <div className="section-heading">
      <div><h3>{title}</h3>{description && <p className="muted">{description}</p>}</div>
      {action}
    </div>
    {children}
  </section>;
}

export function SelectField({ label, devices, value, placeholder, onChange }: {
  label: string; devices: Device[]; value: string; placeholder: string; onChange: (id: string) => void;
}) {
  const { t } = useI18n();
  const id = useId();
  const missing = value && !devices.some(device => device.id === value);
  return <div className="field">
    <label htmlFor={id}>{label}</label>
    <select id={id} value={value} onChange={event => onChange(event.target.value)}>
      <option value="">{placeholder}</option>
      {missing && <option value={value} disabled>{t("deviceUnavailable")}</option>}
      {devices.map(device => <option key={device.id} value={device.id}>{device.label}</option>)}
    </select>
  </div>;
}

export type SignInAction = "begin" | "reopen" | "cancel" | "retry" | "restore";

export function SignInView({
  authorization, configured, action, savedSession, focusOnEntry, signIn, cancel, reopen, retry,
  returnToSession, notice, savedSessionError,
}: {
  authorization: AuthorizationStatus | null; configured: boolean | null; action: SignInAction | null;
  savedSession: LocalSession | undefined; focusOnEntry: boolean;
  signIn: () => void; cancel: () => void; reopen: () => void; retry: () => void;
  returnToSession: () => void; notice?: Notice; savedSessionError?: Message;
}) {
  const { t, render } = useI18n();
  const browserWaiting = authorization?.state === "authorizing";
  const browserOpened = browserWaiting && Boolean(authorization.browserReady || authorization.expiresAt);
  const openingBrowser = action === "begin" || (browserWaiting && !browserOpened);
  const processing = action === "retry" || authorization?.state === "processing"
    || (authorization?.state === "admitted" && !focusOnEntry);
  const restoring = action === "restore";
  const retryAdmission = authorization?.state === "error" && authorization.retryAdmission;
  const idle = !openingBrowser && !browserWaiting && !processing && !restoring;
  const title = restoring ? "openingSavedSession"
    : processing ? "openingYourSession"
      : browserOpened ? "continueInYourBrowser"
        : openingBrowser ? "openingYourBrowser"
          : retryAdmission ? "finishOpening"
            : "signIn";
  const description = restoring ? t("checkingSavedSignIn")
    : processing ? t("keepOpenSession")
      : browserOpened ? authorization?.browserReady
        ? t("finishInBrowser")
        : t("originalTab")
        : openingBrowser ? t("connectingProvider")
          : configured === null ? t("connectingApp")
            : configured === false ? t("useOrganizerApp")
              : t("browserSignInIntro");
  const authError = idle && (authorization?.state === "error" || authorization?.state === "unavailable")
    && !(authorization.savedSessionId && authorization.savedSessionId === savedSession?.id)
    ? render(reasonMessage(authorization.reason, msg(retryAdmission ? "authorizationRetry" : configured === false ? "useOrganizerApp" : "signInFailed"))) : "";
  const message = notice?.message ? render(notice.message) : authError || description;
  const error = notice?.message ? Boolean(notice.error) : Boolean(authError);

  const titleId = useId();
  const statusId = useId();
  const savedErrorId = useId();
  const heading = useRef<HTMLHeadingElement>(null);
  const previousTitle = useRef(focusOnEntry ? "" : title);
  useLayoutEffect(() => {
    if (previousTitle.current !== title) heading.current?.focus();
    previousTitle.current = title;
  }, [title]);

  return <section className="entry" aria-labelledby={titleId}>
    <img className="entry-mark" src={appIcon} width="52" height="52" alt="" />
    <h2 id={titleId} className="view-title" ref={heading} tabIndex={-1}>{t(title)}</h2>
    <div className="entry-message">
      <p id={statusId} className={error ? "entry-description notice error" : "entry-description"} role={error ? "alert" : "status"}>
        {message}
      </p>
    </div>
    <div className="entry-actions actions" aria-describedby={statusId}>
      {browserWaiting && <>
        {authorization.browserReady && <button type="button" className="primary" disabled={Boolean(action)} onClick={reopen}>
          {action === "reopen" ? t("openingBrowserBusy") : t("reopenBrowser")}
        </button>}
        <button type="button" disabled={Boolean(action)} onClick={cancel}>
          {action === "cancel" ? t("canceling") : t("cancelSignIn")}
        </button>
      </>}
      {!browserWaiting && openingBrowser && <button type="button" className="primary" disabled>{t("continueInBrowser")}</button>}
      {idle && configured && <>
        <button className="primary" type="button" onClick={retryAdmission ? retry : signIn}>
          {retryAdmission ? t("retryOpening") : t("continueInBrowser")}
        </button>
        {retryAdmission && <button className="text-button" type="button" onClick={signIn}>{t("startNewSignIn")}</button>}
      </>}
    </div>
    {savedSession && <div className="entry-saved">
      <span className="muted" title={savedSession.id}>{t("sessionShort", { session: savedSession.id.slice(-8) })}</span>
      <button type="button" disabled={!idle} onClick={returnToSession}
        aria-describedby={savedSessionError ? savedErrorId : undefined}>
        {savedSession.status === "completed" ? t("viewSubmittedSession") : t("continueSaved")}
      </button>
      {savedSessionError && <p className="notice error entry-saved-error" role="alert" id={savedErrorId}>{render(savedSessionError)}</p>}
    </div>}
  </section>;
}

const sourceNames = {
  screen_share: "displays",
  camera: "cameras",
  microphone: "microphones",
  system_audio: "systemAudio",
} as const satisfies Record<LiveMediaSource, MessageId>;

export function SessionRules({ status, error, deadline, busy, share, onShare, retry }: {
  status: PolicyStatus | null; error: Failure | null; deadline: number; busy: boolean; share: boolean;
  onShare: (enabled: boolean) => void; retry: () => void;
}) {
  const { t, date } = useI18n();
  const policy = status?.policy;
  const unavailable = Boolean(error) || Boolean(status && !status.online && policy?.required);
  return <section className="session-rules" aria-labelledby="live-rules-title" data-required={policy?.required || undefined}>
    <div className="rules-header">
      <h3 id="live-rules-title">{policy?.required ? t("liveRequired") : t("liveViewing")}</h3>
      {deadline > 0 && <span className="session-deadline">{t("recordingCloses", { date: date(deadline) })}</span>}
    </div>
    {policy?.canPublish && <p className="muted">{t("allowedSourceDescription")}</p>}
    {policy?.canPublish && <ul className="allowed-sources" aria-label={t("allowedSourceList")}>
      {policy.allowedSources.map(source => <li key={source}>{t(sourceNames[source])}</li>)}
    </ul>}
    {policy && !policy.required && policy.canPublish && !error && <label className="choice live-view-choice">
      <input type="checkbox" checked={share} disabled={busy} onChange={event => onShare(event.target.checked)} />
      {t("allowLiveChoice")}
    </label>}
    {policy && !policy.canPublish && <p className="muted">{t("localRecordingOnly")}</p>}
    {!policy && !error && <p role="status" className="muted">{t("checkingRules")}</p>}
    {unavailable && <div className="rules-retry">
      <p role="alert">{t(error ? "verifyRules" : "serverRequired")}</p>
      <button type="button" disabled={busy} onClick={retry}>{t("retryPolicy")}</button>
    </div>}
    {status && !status.online && !unavailable && <p className="muted">{t("verifiedRulesOffline")}</p>}
  </section>;
}

export function DeviceSetup({ policy, platform, setup, devices, busy, onChange, refresh, notice }: {
  policy?: PolicyStatus["policy"]; platform: string; setup: Setup; devices: Devices; busy: boolean;
  onChange: (update: Partial<Setup>) => void; refresh: () => void; notice?: Notice;
}) {
  const { t } = useI18n();
  const needsAccess = platform === "linux" && devices.cameraChecked === false;
  const rules = policy?.devicePolicy;
  const describe = (device: Device) => device.unavailable
    ? { ...device, label: t("unavailableInput", { name: device.label }) } : device;
  return <Section title={t("recordingSources")}
    action={!needsAccess && <button type="button" onClick={refresh} disabled={busy}>
      {busy ? t("checkingDevices") : t("refreshDevices")}
    </button>}>
    <div className="form-rows device-list">
      <dl className="device-roster">
        <DeviceRow label={t("displays")} devices={devices.displays.map(device => ({ ...device, label: deviceDisplayName(device, t) }))} empty={platform === "linux"
          ? t("selectEveryDisplay")
          : t("noDisplays")} />
        <DeviceRow label={t("cameras")} devices={devices.cameras.map(describe)} empty={needsAccess
          ? undefined : t(rules?.require_camera === false ? "optionalCamera" : "noCameras")}
          action={needsAccess && <><button type="button" disabled={busy} onClick={refresh}>
            {busy ? t("waitingPermissionBusy") : t("requestCamera")}
          </button><Feedback notice={notice} /></>} />
        <DeviceRow label={t("microphones")} devices={devices.microphones.map(describe)}
          empty={t(rules?.require_microphone === false ? "optionalMicrophone" : "noMicrophones")} />
      </dl>
      {rules?.strict === false && <p className="muted">{t("permissiveInputs")}</p>}
      {platform !== "virtual" && <fieldset disabled={busy} className="device-options">
        {platform === "linux" ? <SelectField label={t("systemAudio")} devices={devices.audioMonitors}
          value={setup.systemAudio} placeholder={t("off")} onChange={systemAudio => onChange({ systemAudio })} />
          : <div className="form-row"><span className="field-label">{t("systemAudio")}</span>
            <label className="choice"><input type="checkbox" checked={Boolean(setup.systemAudio)} onChange={event =>
              onChange({ systemAudio: event.target.checked ? "default" : "" })} />{t("recordSystemAudio")}</label>
          </div>}
      </fieldset>}
    </div>
    {!needsAccess && <Feedback notice={notice} />}
  </Section>;
}

function DeviceRow({ label, devices, empty, action }: { label: string; devices: Device[]; empty?: string; action?: ReactNode }) {
  return <div className="form-row">
    <dt>{label}</dt>
    <dd>{devices.length ? <ul>{devices.map(device => <li key={device.id}>{device.label}</li>)}</ul>
      : empty && <span className="muted">{empty}</span>}{action}</dd>
  </div>;
}

const sharingMessages = {
  idle: "checkingProctorRequests", disabled: "sharingDisabled", waiting: "sharingWaiting",
  starting: "sharingConnecting", publishing: "sharingPublishing", stopping: "sharingStopping",
  releasing: "sharingReleasing", failed: "sharingRetry",
} as const satisfies Record<ReviewerLiveStatus["state"], MessageId>;

const trackNames = {
  screen_share: "displayNumber", camera: "cameraNumber",
  microphone: "microphoneNumber", system_audio: "systemAudioNumber",
} as const satisfies Record<LiveMediaSource, MessageId>;

export function SharingPanel({ status, canDisable, busy, setEnabled, notice }: {
  status: ReviewerLiveStatus | null; canDisable: boolean; busy: boolean; setEnabled: (enabled: boolean) => void; notice?: Notice;
}) {
  const { t, render } = useI18n();
  const disabled = status?.state === "disabled";
  return <Section title={status?.sessionRequired ? t("liveRequired") : t("liveViewing")}>
    <p className={status?.state === "failed" ? "notice error" : "muted"} role="status">
      {render(reasonMessage(status?.reason, msg(sharingMessages[status?.state ?? "idle"] ?? "checkingProctorRequests")))}
    </p>
    {status?.required && !status.sessionRequired && <p className="muted">{t("requiredUntilRequestEnds")}</p>}
    {status?.tracks.length ? <ul className="live-track-list">{status.tracks.map(track => <li key={track.id}>{t(trackNames[track.kind], { number: track.number })}</li>)}</ul> : null}
    {disabled && status?.canPublish && <p className="muted">{t("enableLiveExplanation")}</p>}
    {((disabled && status?.canPublish) || (canDisable && status && !["starting", "publishing"].includes(status.state))) &&
      <button type="button" className="share-action" disabled={busy} onClick={() => setEnabled(disabled)}>
        {disabled ? t("allowLive") : t("disableLive")}
      </button>}
    <Feedback notice={notice} />
  </Section>;
}

export function SessionReference({ session }: { session: LocalSession }) {
  const { t } = useI18n();
  return <div className="session-reference"><span className="muted">{t("session")}</span> <span title={session.id}>{session.id.slice(-8)}</span></div>;
}
