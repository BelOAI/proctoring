import { useCallback, useEffect, useRef, useState } from "react";

import { describeFailure, type Failure, type Message } from "./i18n";

export type Notice = { message?: Message; error?: boolean; detail?: string };

export function useResource<T>(load: (() => Promise<T>) | null, interval = 2000) {
  const current = useRef<T | null>(null);
  const version = useRef(0);
  const running = useRef<{ version: number; request: Promise<T | undefined> } | null>(null);
  const [value, setValue] = useState<T | null>(null);
  const [error, setError] = useState<Failure | null>(null);

  const publish = useCallback((next: T) => {
    current.current = next;
    setValue(() => next);
    setError(null);
  }, []);

  const apply = useCallback((next: T) => {
    version.current++;
    publish(next);
  }, [publish]);

  const refresh = useCallback((fresh = false) => {
    if (!load) return Promise.resolve(undefined);
    if (fresh) version.current++;
    const read = version.current;
    if (running.current?.version === read) return running.current.request;
    const request = load().then(next => {
      if (read !== version.current) return undefined;
      publish(next);
      return next;
    }, failure => {
      if (read === version.current) setError(describeFailure(failure));
      return undefined;
    }).finally(() => {
      if (running.current?.request === request) running.current = null;
    });
    running.current = { version: read, request };
    return request;
  }, [load, publish]);

  useEffect(() => {
    void refresh(true);
    if (!load) return;
    const timer = window.setInterval(() => { void refresh(); }, interval);
    return () => {
      window.clearInterval(timer);
      version.current++;
    };
  }, [load, interval, refresh]);

  return { value, error, current, apply, refresh };
}

export function useActions<Key extends string>() {
  const locks = useRef(new Set<Key>());
  const [pending, setPending] = useState<ReadonlySet<Key>>(new Set());
  const [notices, setNotices] = useState<Partial<Record<Key, Notice>>>({});

  const report = useCallback((key: Key, notice: Notice) => {
    setNotices(current => ({ ...current, [key]: notice }));
  }, []);

  const run = useCallback(async (key: Key, progress: Message | undefined, task: () => Promise<Message | void>, fallback?: Message) => {
    const active = locks.current;
    if (active.has(key)) return;
    active.add(key);
    setPending(new Set(active));
    report(key, { message: progress });
    try {
      report(key, { message: await task() ?? undefined });
    } catch (error) {
      report(key, { ...describeFailure(error, fallback), error: true });
    } finally {
      active.delete(key);
      setPending(new Set(active));
    }
  }, [report]);

  return { locks, pending, notices, report, run };
}
