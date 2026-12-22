import { useCallback, useEffect, useRef, useState } from "react";
import { api, apiSessionRevision, libraryAction } from "./api";
import { t } from "./i18n";
import { useSnapshot } from "./useSnapshot";
import { useVisiblePolling } from "./useVisiblePolling";
import { refreshDeadline, restoreInventory, type InventoryReply } from "./snapshot";
import type { LibrarySnapshot, LibraryStorage } from "./types";

export function useLibrary(paired: boolean, includeStorage: boolean, browsing: boolean, instance?: string) {
  const [snapshot, setSnapshot, latest] = useSnapshot<LibrarySnapshot | null>(null);
  const [storage, setStorage] = useSnapshot<LibraryStorage | null>(null);
  const [error, setError] = useSnapshot("");
  const [storageError, setStorageError] = useSnapshot("");
  const [submitting, setSubmitting] = useState(false);
  const [refreshAt, setRefreshAt] = useState(0);
  const session = apiSessionRevision();
  const epoch = useRef(0);
  const change = useRef(0);
  const revision = useRef("");
  const reads = useRef<Promise<void> | null>(null);
  const storageReads = useRef<Promise<void> | null>(null);
  const read = useCallback(
    async (manual = false) => {
      if (!paired) return;
      const generation = epoch.current;
      if (reads.current) {
        await reads.current;
        if (!manual || generation !== epoch.current || session !== apiSessionRevision()) return;
      }
      const mutation = change.current;
      const valid = () => generation === epoch.current && session === apiSessionRevision() && mutation === change.current;
      const task = (async () => {
        try {
          const requested = !manual && latest.current ? revision.current : "";
          const path = requested ? `/library?inventoryRevision=${encodeURIComponent(requested)}` : "/library";
          let reply = await api<InventoryReply>(path, manual ? {} : undefined);
          if (!valid()) return;
          let next = restoreInventory(reply, latest.current, requested);
          if (!next && requested) {
            revision.current = "";
            reply = await api<InventoryReply>("/library");
            if (!valid()) return;
            next = restoreInventory(reply, null);
          }
          if (!next) throw new Error(t("Orbit could not complete this request."));
          setSnapshot(next);
          revision.current = reply.inventoryRevision ?? "";
          setError("");
          setRefreshAt((previous) =>
            refreshDeadline(previous, next.refreshAfter, Date.now()),
          );
        } catch (e) {
          if (valid()) {
            revision.current = "";
            setError((e as Error).message);
          }
        }
      })();
      reads.current = task;
      await task;
      if (reads.current === task) reads.current = null;
    },
    [paired, session, instance, latest, setError, setSnapshot],
  );
  const readStorage = useCallback(
    async (manual = false) => {
      if (!paired) return;
      const generation = epoch.current;
      if (storageReads.current) {
        await storageReads.current;
        if (!manual || generation !== epoch.current || session !== apiSessionRevision()) return;
      }
      const task = (async () => {
        try {
          const next = await api<LibraryStorage>(
            "/library/storage",
            manual ? {} : undefined,
          );
          if (generation === epoch.current) {
            setStorage(next);
            setStorageError("");
          }
        } catch (e) {
          if (generation === epoch.current)
            setStorageError((e as Error).message);
        }
      })();
      storageReads.current = task;
      await task;
      if (storageReads.current === task) storageReads.current = null;
    },
    [paired, session, instance, setStorage, setStorageError],
  );
  useEffect(() => {
    epoch.current++;
    revision.current = "";
    reads.current = null;
    storageReads.current = null;
    if (!paired) {
      setSnapshot(null);
      setStorage(null);
      setError("");
      setStorageError("");
    }
    return () => {
      epoch.current++;
    };
  }, [paired, session, instance, setError, setSnapshot, setStorage, setStorageError]);
  // Browsing uses the same last known inventory, with fewer background scans.
  useVisiblePolling(read, !paired ? null : browsing ? 8000 : 2000);
  useVisiblePolling(readStorage, paired && includeStorage ? 2000 : null);
  useEffect(() => {
    if (!refreshAt) return;
    const timer = setTimeout(
      () => setRefreshAt(0),
      Math.max(0, refreshAt - Date.now()),
    );
    return () => clearTimeout(timer);
  }, [refreshAt]);
  const run = useCallback(
    async (action: string, fields: Record<string, unknown> = {}) => {
      if (!paired)
        throw new Error(t("Pair this device before using Library actions."));
      setSubmitting(true);
      try {
        const generation = epoch.current;
        const requestId = `${Date.now().toString(36)}-${Math.random().toString(36).slice(2)}`;
        const mutation = ++change.current;
        const next = await libraryAction<InventoryReply>(action, fields, requestId);
        if (generation === epoch.current && mutation === change.current && session === apiSessionRevision()) {
          // Discard polls already submitted while this action was running.
          change.current++;
          const complete = restoreInventory(next, null);
          if (!complete) throw new Error(t("Orbit could not complete this request."));
          setSnapshot(complete);
          revision.current = next.inventoryRevision ?? "";
        }
        return requestId;
      } finally {
        setSubmitting(false);
      }
    },
    [paired, session, setSnapshot],
  );
  const actionBusy =
    submitting || ["queued", "running"].includes(snapshot?.action?.state || "");
  return {
    submitting,
    snapshot,
    storage,
    error,
    storageError,
    refreshAt,
    read,
    readStorage,
    run,
    actionBusy,
    working: actionBusy || !!snapshot?.storageBusy,
    stale: !!error || !!snapshot?.stale,
    can: (capability: string) =>
      !error &&
      snapshot?.status === "ready" &&
      !snapshot.stale &&
      snapshot.capabilities.includes(capability),
  };
}
export type LibraryModel = ReturnType<typeof useLibrary>;
