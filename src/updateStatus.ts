import { useSyncExternalStore } from "react";
import { api, apiSessionRevision } from "./api";
import { shareSnapshot } from "./snapshot";

export interface UpdateStatus {
  available: boolean;
  updateAvailable: boolean;
  automaticCheckAfter: number;
  runningVersion: string;
  instanceId?: string;
  savedVersion: string;
  latestVersion: string;
  phase: string;
  busy: boolean;
  error: string;
  restartRequired: boolean;
  retryAt: number;
  checkedAt: number;
  checkAfter: number;
  selfRestart?: boolean;
  activationState?: "running" | "saved" | "restarting";
}

type Action = "check" | "restart" | "stop";
type Listener = () => void;

// Settings and the background notice share one clock and one status request.
// Explicit actions supersede an older poll and are never retried by the clock.
function updateSession(revision: number) {
  const automatic = new Set<Listener>();
  const settings = new Set<Listener>();
  let snapshot = { status: null as UpdateStatus | null, error: "", now: Date.now(), restarting: false };
  let timer: ReturnType<typeof setTimeout> | undefined;
  let reading: AbortController | undefined;
  let acting = false;
  let pollAfter = 0;
  let automaticAfter = 0;
  const current = () => revision === apiSessionRevision();
  const publish = (patch: Partial<typeof snapshot>) => {
    snapshot = { ...snapshot, now: Date.now(), ...patch };
    automatic.forEach(notify => notify());
    settings.forEach(notify => notify());
  };
  const accept = (next: UpdateStatus, restart = false) => {
    const status = snapshot.status ? shareSnapshot(snapshot.status, next) : next;
    const restarting = restart || status.phase === "restarting";
    pollAfter = Date.now() + (restarting || status.busy ? 2000 : 60_000);
    automaticAfter = Math.max(status.automaticCheckAfter || 0, status.checkAfter || 0, status.retryAt || 0) * 1000;
    publish({ status, error: "", restarting });
  };
  async function tick() {
    clearTimeout(timer);
    if (!current() || reading || acting || !(automatic.size || settings.size)) return;
    const { status, restarting } = snapshot;
    if (document.hidden && !restarting) return;
    const now = Date.now();
    const check = automatic.size && !restarting && !status?.busy && automaticAfter <= now;
    if (now >= pollAfter) {
      const request = new AbortController();
      reading = request;
      try {
        const next = await api<UpdateStatus>("/updates", check ? { action: "check", automatic: true } : undefined,
          { signal: request.signal });
        if (current() && reading === request) accept(next);
      } catch (error) {
        if (current() && reading === request) {
          pollAfter = Date.now() + (settings.size || restarting || status?.busy ? 2000 : 60_000);
          if (check) automaticAfter = Date.now() + 60_000;
          publish({ error: restarting ? "" : (error as Error).message });
        }
      } finally {
        if (reading === request) {
          reading = undefined;
          schedule();
        }
      }
    } else {
      if (settings.size) publish({});
      schedule();
    }
  }
  function schedule() {
    clearTimeout(timer);
    if (!(automatic.size || settings.size) || !current() || reading || acting) return;
    const { status, restarting } = snapshot;
    if (document.hidden && !restarting) return;
    const now = Date.now();
    const countdown = Math.max(status?.retryAt || 0, status?.checkAfter || 0) * 1000;
    const wake = settings.size && countdown > now ? Math.min(now + 2000, countdown, pollAfter) : pollAfter;
    timer = setTimeout(tick, Math.max(0, wake - now));
  }
  function visible() {
    if (!document.hidden) pollAfter = 0;
    schedule();
  }
  const subscribe = (listeners: Set<Listener>) => (notify: Listener) => {
    if (!settings.size && !automatic.size) document.addEventListener("visibilitychange", visible);
    listeners.add(notify);
    if (!snapshot.status || listeners === settings) pollAfter = 0;
    schedule();
    return () => {
      listeners.delete(notify);
      if (!settings.size && !automatic.size) {
        document.removeEventListener("visibilitychange", visible);
        reading?.abort();
        reading = undefined;
      }
      schedule();
    };
  };
  async function act(action: Action) {
    acting = true;
    clearTimeout(timer);
    reading?.abort();
    reading = undefined;
    try {
      const next = await api<UpdateStatus>("/updates", {
        action, ...(action === "check" ? {} : { confirmed: true }),
      });
      if (current()) accept(next, action === "restart");
      return next;
    } finally {
      acting = false;
      schedule();
    }
  }
  return { revision, notice: subscribe(automatic), settings: subscribe(settings), read: () => snapshot, act };
}

let session: ReturnType<typeof updateSession> | undefined;
const idle = () => () => {};
export function useUpdates(observer: "notice" | "settings" | false) {
  const revision = apiSessionRevision();
  if (session?.revision !== revision) session = updateSession(revision);
  const state = useSyncExternalStore(observer ? session[observer] : idle, session.read);
  return { ...state, act: session.act };
}
