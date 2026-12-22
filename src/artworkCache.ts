import { apiSessionRevision, fetchArtwork, freshRequestId } from "./api";
import type { ArtworkRequest } from "./artworkRoute";

type CachedImage = { url: string; bytes: number; idleSince: number };
type Entry = {
  refs: number;
  controller: AbortController;
  ready: Promise<string>;
  image?: CachedImage;
  idleTimer?: ReturnType<typeof setTimeout>;
};
export type ArtworkLease = {
  ready: Promise<string>;
  imageUrl: () => string | undefined;
  reject: (url: string) => boolean;
  release: () => void;
};
const entries = new Map<string, Entry>();
const maxRecentBytes = 16 * 1024 * 1024;
const maxRecentEntries = 96;
const maxIdleAge = 15 * 60 * 1000;
const failureAge = 30 * 1000;
const failures = new Map<string, number>();
let recentBytes = 0;
let recentEntries = 0;
let expiryTimer: ReturnType<typeof setTimeout> | undefined;

// Only a browser page needs a background timer. Check live leases after
// suspension and arm one wake-up for the oldest remaining idle image.
function sweepRecent() {
  expiryTimer = undefined;
  const now = Date.now();
  for (const [path, entry] of entries) {
    if (entry.refs || !entry.image) continue;
    const remaining = entry.image.idleSince + maxIdleAge - now;
    if (remaining > 0) {
      expiryTimer = setTimeout(sweepRecent, Math.min(remaining, maxIdleAge));
      break;
    }
    removeEntry(path, entry);
  }
}

function leaveRecent(image: CachedImage) {
  recentBytes -= image.bytes;
  if (--recentEntries === 0) {
    clearTimeout(expiryTimer);
    expiryTimer = undefined;
  }
}

function removeEntry(path: string, entry: Entry) {
  entries.delete(path);
  if (entry.refs || !entry.image) return;
  leaveRecent(entry.image);
  URL.revokeObjectURL(entry.image.url);
}

function retain(path: string, entry: Entry, image: CachedImage) {
  // Idle entries are evicted in release order. Active and pending entries
  // share the same index and are skipped when trimming.
  entries.delete(path);
  entries.set(path, entry);
  image.idleSince = Date.now();
  recentBytes += image.bytes;
  recentEntries++;
  for (const [oldestPath, oldest] of entries) {
    if (recentBytes <= maxRecentBytes && recentEntries <= maxRecentEntries) break;
    if (!oldest.refs && oldest.image) removeEntry(oldestPath, oldest);
  }
  if (recentEntries && expiryTimer === undefined && typeof window !== "undefined") sweepRecent();
}

// Collect fast responses promptly, then back off to leave room for other API calls.
function wait(signal: AbortSignal, delay: number) {
  return new Promise<void>((resolve, reject) => {
    const abort = () => { clearTimeout(timer); reject(new Error("Artwork cancelled")); };
    const timer = setTimeout(() => { signal.removeEventListener("abort", abort); resolve(); }, delay);
    signal.addEventListener("abort", abort, { once: true });
    if (signal.aborted) abort();
  });
}
// A browser opens about six connections to Orbit. Pictures use at most three,
// so the game list and download progress never wait behind a screen of covers.
const slots = { active: 0, waiting: [] as (() => void)[], previews: [] as (() => void)[] };
// Undefined when a slot was free, so the first request starts without a wait.
function takeSlot(signal: AbortSignal, preview: boolean): Promise<void> | undefined {
  if (slots.active < 3) { slots.active++; return undefined; }
  return new Promise<void>((resolve, reject) => {
    const waiting = preview ? slots.previews : slots.waiting;
    const go = () => { signal.removeEventListener("abort", abort); slots.active++; resolve(); };
    const abort = () => {
      const at = waiting.indexOf(go);
      if (at >= 0) waiting.splice(at, 1);
      reject(new Error("Artwork cancelled"));
    };
    waiting.push(go);
    signal.addEventListener("abort", abort, { once: true });
    if (signal.aborted) abort();
  });
}
function freeSlot() {
  slots.active--;
  (slots.previews.shift() ?? slots.waiting.shift())?.();
}
function expired(entry: Entry) {
  return entry.refs === 0 && entry.image && Date.now() - entry.image.idleSince >= maxIdleAge;
}

function cacheKey(path: string, scope: string) {
  return JSON.stringify([scope, path]);
}

export function cachedArtwork({ path }: ArtworkRequest, scope = "") {
  const entry = entries.get(cacheKey(path, scope));
  return entry && !expired(entry) ? entry.image?.url : undefined;
}

export function rejectArtwork({ path }: ArtworkRequest, url: string, scope = "") {
  const key = cacheKey(path, scope);
  const entry = entries.get(key);
  if (entry?.image?.url !== url) return false;
  removeEntry(key, entry);
  return true;
}

// Status checks share a slot only when multiple image polls are already
// due. A missing/unknown ticket, or any failed batch, uses the original GET.
type DuePoll = {
  ticket: string;
  due: number;
  session: number;
  signal: AbortSignal;
  finish: (pending: boolean) => void;
};
const polls = new Set<DuePoll>();
const statusLimit = 12;

async function checkDue(first: DuePoll) {
  if (!polls.delete(first)) return;
  const session = apiSessionRevision();
  if (session !== first.session) return first.finish(false);
  const batch = [first];
  const now = Date.now();
  for (const item of polls) {
    if (item.session !== session || item.due > now) continue;
    polls.delete(item);
    batch.push(item);
    if (batch.length === statusLimit) break;
  }
  if (batch.length === 1) return first.finish(false);

  const controller = new AbortController();
  const cancel = () => {
    if (batch.every(item => item.signal.aborted)) controller.abort();
  };
  for (const item of batch) item.signal.addEventListener("abort", cancel);
  let mask = 0;
  try {
    const queued = takeSlot(controller.signal, false);
    if (queued) await queued;
    try {
      const live = batch.filter(item => !item.signal.aborted);
      if (live.length < 2 || session !== apiSessionRevision()) return;
      const tickets = live.map(item => item.ticket).join(",");
      const response = await fetchArtwork(`/api/v1/artwork/status?tickets=${tickets}`, controller.signal);
      if (!response.ok) return;
      const { pending } = await response.json();
      if (session !== apiSessionRevision() || !Number.isInteger(pending) || pending < 0 || pending >= 1 << live.length) return;
      for (let i = 0; i < live.length; i++) {
        if (pending & (1 << i)) mask |= 1 << batch.indexOf(live[i]);
      }
    } finally { freeSlot(); }
  } catch {
    // Every body, including failure and expiry, is handled by the normal request.
  } finally {
    batch.forEach((item, i) => {
      item.signal.removeEventListener("abort", cancel);
      item.finish(!!(mask & (1 << i)));
    });
  }
}

function waitForTicket(ticket: string, signal: AbortSignal, delay: number) {
  return new Promise<boolean>((resolve, reject) => {
    const abort = () => {
      clearTimeout(timer);
      polls.delete(item);
      reject(new Error("Artwork cancelled"));
    };
    const item: DuePoll = {
      ticket, signal, session: apiSessionRevision(), due: Date.now() + delay,
      finish(pending) {
        clearTimeout(timer);
        signal.removeEventListener("abort", abort);
        resolve(pending);
      },
    };
    polls.add(item);
    const timer = setTimeout(() => void checkDue(item), delay);
    signal.addEventListener("abort", abort, { once: true });
    if (signal.aborted) abort();
  });
}

async function pollArtwork(path: string, key: string, policy: ArtworkRequest["policy"], signal: AbortSignal) {
  if ((failures.get(key) ?? 0) > Date.now()) throw new Error("Artwork unavailable");
  failures.delete(key);
  const url = `${path}${path.includes("?") ? "&" : "?"}request=${freshRequestId()}`;
  let ticket: string | undefined;
  let status = 0;
  // Each poll releases its connection while Orbit fetches the source.
  for (let attempt = 0; attempt < 100; attempt++) {
    if (attempt) {
      const maxDelay = status === 202 && policy === "preview" ? 750
        : status === 202 && policy === "cover" ? 1500 : 5000;
      const delay = Math.min(maxDelay, 150 * 2 ** (attempt - 1));
      if (ticket) {
        if (await waitForTicket(ticket, signal, delay)) continue;
      } else await wait(signal, delay);
    }
    if (signal.aborted) throw new Error("Artwork cancelled");
    const queued = takeSlot(signal, policy === "preview");
    if (queued) await queued;
    ticket = undefined;
    try {
      const response = await fetchArtwork(url, signal);
      status = response.status;
      // A logo falls back to the heading when pairing or the provider fails.
      if (status === 202 && policy === "cover" && response.headers.get("Content-Type")?.includes("application/json")) {
        const message = await response.json().catch(() => null);
        if (typeof message?.ticket === "string" && /^[0-9a-f]{66}$/.test(message.ticket)) ticket = message.ticket;
      } else if (status === 202 || (policy !== "text-logo" && [401, 503].includes(status))) {
        await response.arrayBuffer();
      } else {
        const mime = response.headers.get("Content-Type") || "";
        const valid = policy === "text-logo"
          ? response.status === 200 && /^image\/(png|webp)$/.test(mime)
          : response.ok && /^image\/(png|jpeg|webp|gif|avif)$/.test(mime);
        if (!valid) {
          if ((status === 404 || status === 502 || response.ok) && !signal.aborted) {
            failures.set(key, Date.now() + failureAge);
            if (failures.size > maxRecentEntries) {
              const oldest = failures.keys().next().value;
              if (oldest !== undefined) failures.delete(oldest);
            }
          }
          throw new Error("Artwork unavailable");
        }
        return await response.blob();
      }
    } finally { freeSlot(); }
  }
  throw new Error("Artwork unavailable");
}

export function acquireArtwork({ path, policy }: ArtworkRequest, scope = ""): ArtworkLease {
  const key = cacheKey(path, scope);
  let entry = entries.get(key);
  if (entry && expired(entry)) {
    removeEntry(key, entry);
    entry = undefined;
  }
  if (!entry) {
    const controller = new AbortController();
    entry = { refs: 0, controller, ready: Promise.resolve("") };
    const current = entry;
    entries.set(key, current);
    const timeout = setTimeout(() => controller.abort(), 60000);
    current.ready = pollArtwork(path, key, policy, controller.signal).then(blob => {
      if (controller.signal.aborted) throw new Error("Artwork cancelled");
      const objectUrl = URL.createObjectURL(blob);
      current.image = { url: objectUrl, bytes: blob.size, idleSince: 0 };
      if (!current.refs) {
        clearTimeout(current.idleTimer);
        retain(key, current, current.image);
      }
      return objectUrl;
    }).catch(error => {
      clearTimeout(current.idleTimer);
      if (entries.get(key) === current) removeEntry(key, current);
      throw error;
    }).finally(() => clearTimeout(timeout));
  }
  clearTimeout(entry.idleTimer);
  if (!entry.refs && entry.image) leaveRecent(entry.image);
  entry.refs++;
  let released = false;
  return {
    ready: entry.ready,
    imageUrl: () => released ? undefined : entry.image?.url,
    reject(url) {
      if (released || entry.image?.url !== url) return false;
      if (entries.get(key) === entry) removeEntry(key, entry);
      return true;
    },
    release() {
      if (released) return;
      released = true; entry.refs--;
      if (entry.refs) return;
      if (entry.image) {
        if (entries.get(key) === entry) retain(key, entry, entry.image);
        else URL.revokeObjectURL(entry.image.url);
      } else if (entries.get(key) === entry) {
        // Give the next screen time to attach to a request already underway.
        entry.idleTimer = setTimeout(() => {
          if (entry.refs || entries.get(key) !== entry) return;
          removeEntry(key, entry);
          entry.controller.abort();
        }, 750);
      }
    },
  };
}
