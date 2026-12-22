import { t } from "./i18n";

const tokenKey = "orbit.pairing.v1";
let token = (() => {
  try {
    return localStorage.getItem(tokenKey) || "";
  } catch {
    return "";
  }
})();
let sessionRevision = 0;
export const apiSessionRevision = () => sessionRevision;

export function setToken(value: string) {
  if (token !== value) sessionRevision++;
  token = value;
  try {
    localStorage.setItem(tokenKey, value);
  } catch {
    /* Session-only pairing remains usable. */
  }
}
const requestSession = `${Date.now().toString(36)}-${Math.random().toString(36).slice(2)}`;
let requestNumber = 0;
export const freshRequestId = () => `${requestSession}-${++requestNumber}`;
// Artwork uses the same pairing authority as every other API call. Keep tokens
// in headers, never in image URLs or persistent artwork files.
export function fetchArtwork(path: string, signal: AbortSignal) {
  return fetch(path, {
    headers: token ? { Authorization: `Bearer ${token}` } : {},
    cache: "no-store",
    signal,
  });
}
export function libraryAction<T>(action: string, fields: Record<string, unknown>, requestId: string) {
  const versionAction = ["preview-version", "replace-version", "cancel-replacement"].includes(action);
  return api<T>(versionAction ? "/library/versions" : "/library/actions", { ...fields, action, requestId });
}

export class ApiError extends Error {
  constructor(
    message: string,
    public status: number,
    public retryAfter?: number,
  ) {
    super(message);
  }
}
// A slow Wi-Fi phone needs longer than 12 s for the whole game list.
export async function api<T>(path: string, body?: unknown, {
  timeoutMs = 12000,
  signal,
  viewRevision,
}: { timeoutMs?: number; signal?: AbortSignal; viewRevision?: string } = {}): Promise<T> {
  const controller = new AbortController();
  const abort = () => controller.abort();
  if (signal?.aborted) abort();
  else signal?.addEventListener("abort", abort, { once: true });
  const timeout = setTimeout(() => controller.abort(), timeoutMs);
  try {
    const response = await fetch(`/api/v1${path}`, {
      method: body === undefined ? "GET" : "POST",
      headers: {
        ...(token ? { Authorization: `Bearer ${token}` } : {}),
        ...(body === undefined ? {} : { "Content-Type": "application/json" }),
      },
      body: body === undefined ? undefined : JSON.stringify(body),
      signal: controller.signal,
    });
    if (response.ok && viewRevision && response.headers.get("X-Orbit-View-Revision") !== viewRevision) {
      // Publication or a service restart raced the system poll. Discard
      // the old target before spending time parsing the list.
      controller.abort();
      throw new ApiError(t("Catalogue refresh is unavailable."), 409);
    }
    const data = await response.json();
    if (!response.ok)
      // Orbit's fixed messages are catalogue keys, so they arrive translated.
      throw new ApiError(
        t(data.error || "Orbit could not complete this request."),
        response.status,
        typeof data.retryAfter === "number" ? data.retryAfter : undefined,
      );
    return data as T;
  } finally {
    clearTimeout(timeout);
    signal?.removeEventListener("abort", abort);
  }
}
