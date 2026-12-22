import { useCallback, useEffect, useRef, useState } from "react";
import { api, ApiError, setToken } from "./api";
import { type CatalogueIdentity, catalogueKey, catalogueViews, loadViews, type Views } from "./catalog/views";
import { FavoriteCache, requestFavorites, type FavoriteReply } from "./favorites";
import { t } from "./i18n";
import { useSnapshot } from "./useSnapshot";
import { useVisiblePolling } from "./useVisiblePolling";
import type {
  Bundle,
  BrowserSession,
  Game,
  Job,
  Storage,
  System,
} from "./types";

type Activity = FavoriteReply & {
  downloads: Job[];
  storage: Storage[];
  browser: BrowserSession;
  bundle?: Bundle;
};

export function useOrbit(quietView: boolean) {
  const [addons, setAddons] = useSnapshot<Game[]>([]);
  // Get everything's Download all: polled while one runs or while a page shows its progress.
  const [bundle, setBundle] = useSnapshot<Bundle | null>(null);
  const bundleWatchers = useRef(0),
    bundleLoaded = useRef(false),
    bundleActive = useRef(false);
  const [games, setGames] = useSnapshot<Game[]>([]),
    [favorites, setFavorites] = useSnapshot<string[]>([]),
    [jobs, setJobs] = useSnapshot<Job[]>([]),
    [storage, setStorage] = useSnapshot<Storage[]>([]);
  const [ready, setReady] = useSnapshot(false);
  const [catalogueFailure, setCatalogueFailure] = useSnapshot<{ message: string; retry: boolean } | null>(null);
  const [catalogueRetryError, setCatalogueRetryError] = useSnapshot("");
  const [catalogueRetryBusy, setCatalogueRetryBusy] = useState(false);
  const [browser, setBrowser] = useSnapshot<BrowserSession | null>(null);
  const [system, setSystem] = useSnapshot<System | null>(null),
    [error, setError] = useSnapshot("");
  const [catalogueSystem, setCatalogueSystem] = useSnapshot<CatalogueIdentity | null>(null);
  const [favoriteCache] = useState(() => new FavoriteCache());
  const alive = useRef(true),
    polling = useRef<Promise<void> | null>(null),
    catalogueRequest = useRef<{ key: string; controller: AbortController; promise: Promise<void> } | null>(null),
    catalogueTarget = useRef(""),
    loadedCatalogue = useRef<Views>({ key: "", target: "" }),
    catalogueAttempt = useRef({ key: "", next: 0, failures: 0 }),
    localSessionLoaded = useRef(false),
    failures = useRef(0),
    loadedVersion = useRef(""),
    latestVersion = useRef("");
  const loadCatalogue = useCallback((sys: System) => {
    const next = catalogueViews(sys);
    const { key, target } = next;
    catalogueTarget.current = target;
    const inFlight = catalogueRequest.current;
    if (inFlight?.key !== target) inFlight?.controller.abort();
    const loaded = loadedCatalogue.current;
    if (loaded.target === target) return;
    if (inFlight?.key === target && !inFlight.controller.signal.aborted) return inFlight.promise;
    const attempt = catalogueAttempt.current;
    if (attempt.key === key && Date.now() < attempt.next) return;
    const controller = new AbortController();
    const request = (async () => {
      try {
        const views = await loadViews(next, loaded, controller.signal);
        if (!alive.current || controller.signal.aborted || catalogueTarget.current !== target) return;
        if (views.games) setGames(views.games);
        if (views.addons) setAddons(views.addons);
        if (loaded.key !== key) {
          const { version, instanceId, catalogueRevision, firmware } = sys;
          setCatalogueSystem({ version, instanceId, catalogueRevision, firmware });
        }
        loadedCatalogue.current = next;
        // Coalesce provider changes. A new published catalogue loads immediately.
        catalogueAttempt.current = { key, next: Date.now() + 10_000, failures: 0 };
      } catch (error) {
        if (!alive.current || controller.signal.aborted || catalogueTarget.current !== target) return;
        const failures = attempt.key === key ? attempt.failures + 1 : 1;
        catalogueAttempt.current = { key, next: Date.now() + Math.min(30_000, 2000 * 2 ** (failures - 1)), failures };
        if (!loaded.key) throw error;
      } finally {
        controller.abort();
        if (catalogueRequest.current?.controller === controller) catalogueRequest.current = null;
      }
    })();
    catalogueRequest.current = { key: target, controller, promise: request };
    return request;
  }, [setAddons, setCatalogueSystem, setGames]);
  const refresh = useCallback(() => {
    if (polling.current) return polling.current;
    const request = (async () => {
      try {
        const needsBundle = !bundleLoaded.current || bundleActive.current || bundleWatchers.current > 0;
        const favoritePoll = favoriteCache.poll();
        const { activity, ...sys } = await api<System & { activity?: Activity }>(
          (needsBundle ? "/system?activity=bundle" : "/system?activity=1") + favoritePoll.query,
        );
        if (!alive.current) return;
        if (sys.startupComplete === false || sys.catalogueStartup === "loading" ||
            sys.catalogueStartup === "failed") {
          favoriteCache.reset();
          catalogueTarget.current = "";
          catalogueRequest.current?.controller.abort();
          setReady(false);
          failures.current = 0;
          setError("");
          setCatalogueFailure(sys.catalogueStartup === "failed" ? {
            message: t(sys.catalogueStartupError || "Catalogue refresh is unavailable."),
            retry: sys.catalogueRetryAvailable === true,
          } : null);
          if (sys.catalogueStartup !== "failed") setCatalogueRetryError("");
          return;
        }
        setCatalogueFailure(null);
        setCatalogueRetryError("");
        const catalogueLoad = loadCatalogue(sys);
        if (!loadedCatalogue.current.key) {
          await catalogueLoad;
          if (!alive.current || !loadedCatalogue.current.key) return;
        }
        if (
          sys.localSessionAvailable &&
          (!localSessionLoaded.current || !sys.paired)
        ) {
          const session = await api<{ token: string; pairCode: string }>(
            "/session",
          );
          if (!alive.current) return;
          setToken(session.token);
          localSessionLoaded.current = true;
          sys.paired = true;
        }
        // The console grants normal API access to direct LAN clients.
        if (sys.localNetworkAccess) sys.paired = true;
        // Older services return activity separately. Their queue, drives or
        // provider status can be slow even when the storefront can open.
        loadedVersion.current ||= sys.version;
        latestVersion.current = sys.version;
        setSystem(sys);
        setReady(true);
        if (sys.paired) {
          const [queue, drives, savedFavorites, providerBrowser] = activity
            ? [activity.downloads, activity.storage, activity, activity.browser] as const
            : await Promise.all([
              api<Job[]>("/downloads"),
              api<Storage[]>("/storage"),
              requestFavorites(),
              api<BrowserSession>("/browser"),
            ]);
          if (alive.current) {
            setJobs(queue);
            setStorage(drives);
            favoritePoll.apply(sys.instanceId, savedFavorites, setFavorites);
            setBrowser(providerBrowser);
          }
          if (alive.current && sys.bundleProtocol === 1 && (needsBundle || bundleWatchers.current > 0)) {
            const status = activity?.bundle ?? await api<Bundle>("/bundles");
            bundleLoaded.current = true;
            bundleActive.current = status.state === "running" || status.state === "page";
            if (alive.current) setBundle(status);
          }
        } else {
          setJobs([]);
          setStorage([]);
          favoriteCache.reset();
          setFavorites([]);
          setBrowser(null);
          setBundle(null);
          bundleLoaded.current = false;
          bundleActive.current = false;
        }
        if (!alive.current) return;
        failures.current = 0;
        setError("");
      } catch (e) {
        if (!alive.current) return;
        // Orbit's own refusals show at once. A dropped or slow request on Wi-Fi
        // is retried by the next poll; only several in a row mean Orbit is gone.
        if (e instanceof ApiError) setError(e.message);
        else if (++failures.current >= 3) setError(t("Connection lost. Reconnecting to Orbit…"));
      } finally {
        polling.current = null;
      }
    })();
    polling.current = request;
    return request;
  }, [favoriteCache, loadCatalogue, setBrowser, setBundle, setCatalogueFailure, setCatalogueRetryError, setError, setFavorites, setJobs, setReady, setStorage, setSystem]);
  useEffect(() => {
    alive.current = true;
    return () => {
      alive.current = false;
      favoriteCache.reset();
      catalogueRequest.current?.controller.abort();
    };
  }, [favoriteCache]);
  const quiet = ready && quietView && system?.power?.state !== "countdown" && !browser?.active &&
    bundle?.state !== "running" && bundle?.state !== "page";
  useVisiblePolling(refresh, quiet ? 4000 : 2000);
  // Reconnect asks Orbit again instead of reloading the page, which re-downloads
  // everything over a weak connection. Only a newer Orbit needs its new page.
  const reconnect = async () => {
    await polling.current;
    favoriteCache.reset();
    await refresh();
    if (alive.current && loadedVersion.current && latestVersion.current !== loadedVersion.current)
      location.reload();
  };
  const retryCatalogue = async () => {
    setCatalogueRetryBusy(true);
    setCatalogueRetryError("");
    try {
      await api("/catalog/startup", {});
      await polling.current;
      await refresh();
    } catch (e) {
      setCatalogueRetryError(e instanceof ApiError ? e.message : t("Could not connect to the catalogue."));
    } finally {
      setCatalogueRetryBusy(false);
    }
  };
  const pair = async (code: string) => {
    const result = await api<{ token: string }>("/pair", { code });
    setToken(result.token);
    favoriteCache.reset();
    await polling.current;
    await refresh();
  };
  const download = async (
    releaseId: string,
    storageId: string,
    // "auto" (or no value) lets Orbit choose: TorBox when it already has the
    // file cached, otherwise the provider directly (asking TorBox to cache
    // the file in the background when it can). "direct"/"torbox" force one.
    delivery: "auto" | "direct" | "torbox" = "auto",
  ) => {
    await api("/downloads", { releaseId, storageId, delivery });
    await polling.current;
    await refresh();
  };
  const openProvider = async (releaseId: string, storageId: string) => {
    const status = await api<BrowserSession>("/browser", {
      action: "start",
      returnToOrbit: true,
      releaseId,
      storageId,
    });
    if (alive.current) setBrowser(status);
    await polling.current;
    await refresh();
  };
  const fetchPspkgLinks = async (releaseId: string, gameId: string) => {
    const status = await api<BrowserSession>("/browser", {
      action: "pspkg-links", releaseId, gameId, returnToOrbit: true,
    });
    if (alive.current) setBrowser(status);
    await polling.current;
    await refresh();
  };
  const downloadPspkgLink = async (releaseId: string, linkId: string, storageId: string, delivery: "direct" | "torbox") => {
    const status = await api<BrowserSession>("/browser", {
      action: "pspkg-download", releaseId, linkId, storageId, delivery, returnToOrbit: true,
    });
    if (alive.current) setBrowser(status);
    await polling.current;
    await refresh();
  };
  const cancelProvider = async (id: string) => {
    const status = await api<BrowserSession>("/browser", {
      action: "cancel",
      id,
    });
    if (alive.current) setBrowser(status);
    await polling.current;
    await refresh();
  };
  const action = async (id: string, name: string, deletePartial = false, password?: string) => {
    await api(`/downloads/${id}/${name}`, { deletePartial, ...(password === undefined ? {} : { password }) });
    await polling.current;
    await refresh();
  };
  // Download all: the answer is the bundle's status.
  const changeBundle = async (body: Record<string, unknown>) => {
    const status = await api<Bundle>("/bundles", body);
    bundleActive.current = status.state === "running" || status.state === "page";
    if (alive.current) setBundle(status);
    await polling.current;
    await refresh();
    return status;
  };
  const startBundle = (body: Record<string, unknown>) => changeBundle(body);
  const cancelBundle = (id: string) => changeBundle({ action: "cancel", id });
  // A page that shows a bundle's progress keeps it fresh while open.
  const watchBundle = useCallback(() => {
    bundleWatchers.current += 1;
    return () => {
      bundleWatchers.current -= 1;
    };
  }, []);
  const clearHistory = async (status: "complete" | "cancelled") => {
    await api("/downloads/clear-history", { status });
    await polling.current;
    await refresh();
  };
  // The last favourite added or removed, for the notice every look shows.
  const [favoriteNotice, setFavoriteNotice] = useState<{ added: boolean; at: number } | null>(null);
  const favorite = async (gameId: string, value: boolean, aliases?: string[]) => {
    if (await favoriteCache.change(aliases ?? [gameId], value, setFavorites) && alive.current) {
      setFavoriteNotice({ added: value, at: Date.now() });
    }
  };
  return {
    games, addons,
    catalogueSystem,
    catalogueCurrent: !!catalogueSystem && !!system && catalogueKey(catalogueSystem) === catalogueKey(system),
    bundle,
    startBundle,
    cancelBundle,
    watchBundle,
    browser,
    ready,
    openProvider,
    fetchPspkgLinks,
    downloadPspkgLink,
    cancelProvider,
    favorites,
    favorite,
    favoriteNotice,
    clearHistory,
    jobs,
    storage,
    system,
    error,
    refresh,
    reconnect,
    catalogueFailure,
    catalogueRetryError,
    catalogueRetryBusy,
    retryCatalogue,
    pair,
    download,
    action,
  };
}
