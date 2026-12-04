import { createContext, useContext, useLayoutEffect, useMemo, useState, type ReactNode } from "react";
import { en } from "./locales/en";
import { ru } from "./locales/ru";

export type Locale = "en" | "ru";
export type LanguagePreference = "system" | Locale;
export type MessageId = keyof typeof en;
type Names<Template extends string> = Template extends `${string}{${infer Name}}${infer Remaining}`
  ? Name | Names<Remaining> : never;
type Parameters<Key extends MessageId> = Record<Names<(typeof en)[Key]>, string | number>;
type Arguments<Key extends MessageId> = Names<(typeof en)[Key]> extends never
  ? [] : [params: Parameters<Key>];
export type Message = { id: MessageId; params?: Readonly<Record<string, string | number>> };
export type Translator = <Key extends MessageId>(id: Key, ...args: Arguments<Key>) => string;
export type Failure = { message: Message; detail?: string };
export type NativeReason = { code: string; params?: Record<string, unknown> };

const storageKey = "proctoring.locale";

export function msg<Key extends MessageId>(id: Key, ...[params]: Arguments<Key>): Message {
  return { id, params };
}

class ActionFailure extends Error {
  constructor(readonly failure: Failure) {
    super(failure.detail ?? failure.message.id);
  }
}

export function fail(message: Message, detail?: unknown) {
  return new ActionFailure({ message, detail: detail == null ? undefined : failureDetail(detail) });
}

function failureDetail(value: unknown) {
  if (typeof value === "object" && value !== null && "detail" in value && typeof value.detail === "string") return value.detail;
  if (value instanceof Error) return value.message;
  if (typeof value === "object" && value !== null) {
    try { return JSON.stringify(value); } catch { /* Keep a readable fallback for non-JSON errors. */ }
  }
  return String(value);
}

export function describeFailure(value: unknown, fallback = msg("operationFailed")): Failure {
  if (value instanceof ActionFailure) return value.failure;
  return { message: typeof value === "object" && value !== null && "code" in value && typeof value.code === "string"
    ? reasonMessage(value as NativeReason, fallback) : fallback, detail: failureDetail(value) };
}

export function reasonMessage(reason: NativeReason | null | undefined, fallback: Message): Message {
  switch (reason?.code) {
    case "authorization_expired": return msg("authorizationExpired");
    case "authorization_canceled": return msg("authorizationCanceled");
    case "authorization_denied": return msg("authorizationDenied");
    case "authorization_retry": return msg("authorizationRetry");
    case "authorization_restart": return msg("authorizationRestart");
    case "saved_credential_locked": return msg("credentialStoreLocked");
    case "saved_credential_missing": return msg("authorizationMissingCredential");
    case "saved_upload_expired": return msg("authorizationUploadExpired");
    case "storage_unavailable": return msg("uploadStorageUnavailable");
    case "storage_status": return typeof reason.params?.status === "number"
      ? msg("uploadStorageRejected", { status: String(reason.params.status) }) : fallback;
    case "server_status": return typeof reason.params?.status === "number"
      ? msg("serverReturnedStatus", { status: String(reason.params.status) }) : fallback;
    case "local_evidence_unreadable": return msg("localEvidenceUnreadable");
    case "server_unavailable": return msg("uploadServerUnavailable");
    case "upload_url_expired": return msg("uploadLinkExpired");
    case "pending_evidence": return msg("submissionWaitingEvidence");
    case "upload_deadline_passed": return msg("uploadDeadlinePassedBlock");
    case "policy_changed": return msg("verifyRules");
    case "live_required": return msg("livePolicyRequired");
    case "live_request_required": return msg("requiredUntilRequestEnds");
    case "devices_changed": return msg("devicesChanged");
    case "recording_window_expired": return msg("windowClosed");
    case "recording_failed": return msg("recordingFailedHelp");
    case "gaze_unavailable": return msg("gazeUnavailableHelp");
    case "sharing_failed": return msg("sharingRetry");
    case "receipt_required": return msg("receiptRequired");
    case "policy_unavailable": return msg("connectBeforeStart");
    case "recording_changed": return msg("recordingChanged");
    case "capture_active": return msg("stopBeforeContinue");
    case "update_blocked": return msg("installBlocked");
    default: return fallback;
  }
}

function preferenceFromStorage(): LanguagePreference {
  try {
    const saved = window.localStorage.getItem(storageKey);
    return saved === "en" || saved === "ru" ? saved : "system";
  } catch {
    return "system";
  }
}

export function resolveLocale(preference: LanguagePreference, languages: readonly string[]): Locale {
  if (preference !== "system") return preference;
  for (const language of languages) {
    const primary = language.toLowerCase().split("-")[0];
    if (primary === "en" || primary === "ru") return primary;
  }
  return "en";
}

function systemLanguages() {
  return navigator.languages?.length ? navigator.languages : [navigator.language];
}

export function pluralMessage(group: "filesRemoved" | "interrupted", count: number): Message {
  return { id: `${group}Other`, params: { count } };
}

function localeTools(locale: Locale) {
  const catalog = locale === "ru" ? ru : en;
  const dateTime = new Intl.DateTimeFormat(locale, { dateStyle: "medium", timeStyle: "short" });
  const pluralRules = new Intl.PluralRules(locale);
  const numbers = [0, 1, 2].map(digits => new Intl.NumberFormat(locale, {
    minimumFractionDigits: digits, maximumFractionDigits: digits,
  }));
  const number = (value: number, digits: 0 | 1 | 2 = 0) => numbers[digits].format(value);
  const plural = (count: number) => {
    switch (pluralRules.select(count)) {
      case "one": return "One";
      case "few": return "Few";
      case "many": return "Many";
      default: return "Other";
    }
  };
  const render = (message: Message) => {
    let id = message.id;
    const count = message.params?.count;
    if (typeof count === "number") {
      if (id === "filesRemovedOther") id = `filesRemoved${plural(count)}`;
      if (id === "interruptedOther") id = `interrupted${plural(count)}`;
    }
    return catalog[id].replace(/\{(\w+)\}/g, (_, name: string) => {
      const value = message.params?.[name];
      return typeof value === "number" ? number(value) : value ?? "";
    });
  };
  const t: Translator = (id, ...args) => render(msg(id, ...args));
  const date = (timestamp: number) => {
    const value = new Date(timestamp * 1000);
    return timestamp > 0 && Number.isFinite(value.getTime()) ? dateTime.format(value) : "—";
  };
  return { t, render, date, number };
}

type I18n = ReturnType<typeof localeTools> & {
  locale: Locale;
  preference: LanguagePreference;
  setPreference: (value: LanguagePreference) => void;
};

const LocaleContext = createContext<I18n | undefined>(undefined);

export function I18nProvider({ children }: { children: ReactNode }) {
  const [preference, setSavedPreference] = useState(preferenceFromStorage);
  const [languages, setLanguages] = useState(systemLanguages);
  const locale = resolveLocale(preference, languages);

  useLayoutEffect(() => {
    document.documentElement.lang = locale;
  }, [locale]);

  useLayoutEffect(() => {
    const update = () => setLanguages(systemLanguages());
    window.addEventListener("languagechange", update);
    return () => window.removeEventListener("languagechange", update);
  }, []);

  const context = useMemo<I18n>(() => ({
    ...localeTools(locale), locale, preference,
    setPreference(value) {
      setSavedPreference(value);
      try {
        window.localStorage.setItem(storageKey, value);
      } catch {
        // The selection remains active in this window if local storage is unavailable.
      }
    },
  }), [locale, preference]);

  return <LocaleContext.Provider value={context}>{children}</LocaleContext.Provider>;
}

export function useI18n() {
  const context = useContext(LocaleContext);
  if (!context) throw new Error("An I18nProvider is required.");
  return context;
}
