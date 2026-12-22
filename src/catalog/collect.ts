import { useEffect, useMemo, useState } from "react";
import { api, ApiError, apiSessionRevision, freshRequestId } from "../api";
import { t } from "../i18n";
import { type GameInsights, mergeInsights } from "../insights";
import { gamePlatform, type PlayStationPlatform } from "../platform";
import type { Game, GameDetailMetadata, Release, System } from "../types";
import { mergeGameMetadata } from "./categorize";
import { createMetadataCache, metadataScope, METADATA_BATCH_SIZE } from "./metadataCache";
import { catalogueAnchor } from "./qualify";
import { shareSnapshot } from "../snapshot";

export const CATALOG_STEP = METADATA_BATCH_SIZE;

export function pageMetadataIds(games: Game[]) {
  return [...new Set(games.flatMap(game => {
    const id = catalogueAnchor(game)?.id;
    return id ? [id] : [];
  }))].join(",");
}

export function catalogueMetadataBatches(games: Game[]) {
  return Array.from({ length: Math.ceil(games.length / CATALOG_STEP) }, (_, index) =>
    pageMetadataIds(games.slice(index * CATALOG_STEP, (index + 1) * CATALOG_STEP)));
}

type CatalogueMetadata = Partial<Release> & Pick<Release, "id">;
type MetadataBatch = {
  rows: Map<string, CatalogueMetadata>;
  attempts: number;
  retryAt: number;
};
const catalogueMetadata = createMetadataCache(async (ids) => {
  const result = await api<{ games: CatalogueMetadata[] }>(
    `/catalog/metadata?ids=${encodeURIComponent(ids.join(","))}`,
  );
  return new Map(result.games.map(row => [row.id, row]));
}, () => 15 * 60 * 1000, 1024);

type ProjectedRow = {
  game: Game;
  metadata?: CatalogueMetadata;
  deferCover: boolean;
  result: Game;
};

// One projection per visible slot, scoped to this list. A retry may fill
// only some anchors in a page, and shared-cache hits may change independently.
function pageProjector(scope: string) {
  let pages: { ids: string; rows: ProjectedRow[] }[] = [];
  return (games: Game[], batches: string[], loaded?: Map<string, MetadataBatch>) => {
    pages.length = batches.length;
    const output: Game[] = [];
    for (let i = 0; i < batches.length; i++) {
      const ids = batches[i];
      const batch = loaded?.get(ids);
      const start = i * CATALOG_STEP;
      const count = Math.min(games.length - start, CATALOG_STEP);
      if (pages[i]?.ids !== ids) pages[i] = { ids, rows: [] };
      const rows = pages[i].rows;
      rows.length = count;
      for (let j = 0; j < count; j++) {
        const game = games[start + j];
        const anchor = catalogueAnchor(game);
        if (!anchor) {
          delete rows[j];
          output.push(game);
          continue;
        }
        const known = batch?.rows.get(anchor.id);
        const cached = known ? undefined : catalogueMetadata.peek(scope, anchor.id);
        const metadata = known ?? cached?.row;
        const deferCover = !cached && !batch;
        const last = rows[j];
        if (last?.game === game && last.metadata === metadata && last.deferCover === deferCover) {
          output.push(last.result);
          continue;
        }
        const result = { ...game };
        if (metadata) {
          mergeGameMetadata(result, { ...anchor, ...metadata });
          result.cover = metadata.cover || game.cover;
          result.insights = mergeInsights(metadata.insights, game.insights);
          result.genre = metadata.genre ?? game.genre;
          result.tagline = metadata.tagline ?? game.tagline;
          result.description = metadata.description ?? game.description;
          result.publisher = metadata.publisher ?? game.publisher;
        } else result.deferCover = deferCover;
        rows[j] = { game, metadata, deferCover, result };
        output.push(result);
      }
    }
    return output;
  };
}

export function useCatalogueMetadata(games: Game[], active: boolean, scope: string, reset: object) {
  const batches = useMemo(() => catalogueMetadataBatches(games), [games]);
  const [snapshot, setSnapshot] = useState<{ scope: string; reset: object; batches: Map<string, MetadataBatch> }>();
  const loaded = snapshot?.scope === scope && snapshot.reset === reset ? snapshot.batches : undefined;
  useEffect(() => {
    setSnapshot(current => {
      if (!current || current.scope !== scope || current.reset !== reset) return undefined;
      const visible = new Set(batches);
      let retained = current.batches;
      for (const ids of current.batches.keys()) {
        if (visible.has(ids)) continue;
        if (retained === current.batches) retained = new Map(retained);
        retained.delete(ids);
      }
      return retained === current.batches ? current : { ...current, batches: retained };
    });
  }, [batches, scope, reset]);
  const pending = active ? batches.find((ids) => ids && !loaded?.has(ids)) : undefined;
  let next = pending;
  if (active && !next && loaded) {
    let earliest = Infinity;
    for (const ids of batches) {
      const retryAt = loaded.get(ids)?.retryAt;
      if (!retryAt || retryAt >= earliest) continue;
      earliest = retryAt;
      next = ids;
    }
  }
  const previous = next ? loaded?.get(next) : undefined;
  useEffect(() => {
    if (!next) return;
    let live = true;
    const ids = next.split(",");
    // Let consecutive search and filter changes settle. Appending another
    // visible batch leaves the current request in flight.
    const delay = previous ? Math.max(0, previous.retryAt - Date.now())
      : ids.every(id => catalogueMetadata.peek(scope, id)) ? 0 : 120;
    const timer = setTimeout(() => {
      const rows = new Map(previous?.rows);
      void Promise.allSettled(ids.filter(id => !rows.has(id)).map(id => catalogueMetadata.load(scope, id))).then(results => {
        if (!live) return;
        let failed = false;
        for (const result of results) {
          if (result.status === "fulfilled" && result.value) rows.set(result.value.id, result.value);
          if (result.status === "rejected" &&
              (!(result.reason instanceof ApiError) || result.reason.status >= 500 || result.reason.status === 429))
            failed = true;
        }
        const attempts = (previous?.attempts ?? 0) + 1;
        const retryAt = failed && attempts < 4 ? Date.now() + 3500 * 2 ** (attempts - 1) : 0;
        setSnapshot((current) => {
          const completed = new Map(current?.scope === scope && current.reset === reset ? current.batches : undefined);
          completed.set(next, { rows, attempts, retryAt });
          return { scope, reset, batches: completed };
        });
      });
    }, delay);
    return () => {
      clearTimeout(timer);
      live = false;
    };
  }, [next, previous, scope, reset]);
  const project = useMemo(() => pageProjector(scope), [scope, reset]);
  return useMemo(() => project(games, batches, loaded), [project, games, batches, loaded]);
}

export type TitleDetails = GameDetailMetadata & {
  releases: Release[];
  pspkg: { id: string; title: string; titleIdMatch: boolean; platform?: PlayStationPlatform; gameId?: string }[];
  pspkgIndexed: boolean;
  releaseDate?: string;
  textLogo?: string;
  insights?: GameInsights;
};

const titleDetails = createMetadataCache(async (ids) => {
  if (ids.length > 1) {
    try {
      const { titles } = await api<{ titles?: Record<string, TitleDetails> }>(
        `/community-titles?ids=${encodeURIComponent(ids.join(","))}`,
      );
      if (titles) return new Map<string, TitleDetails | Error>(Object.entries(titles));
    } catch (error) {
      if (!(error instanceof ApiError && error.status === 404)) throw error;
    }
  }
  const titles = await Promise.all(ids.map(async (id) => {
    try {
      const detail = await api<TitleDetails>(`/community-title?release=${encodeURIComponent(id)}`);
      return [id, detail] as const;
    } catch (error) {
      return [id, error instanceof Error ? error : new Error(String(error))] as const;
    }
  }));
  return new Map<string, TitleDetails | Error>(titles);
}, row => row ? 5 * 60 * 1000 : 30 * 1000, 256);

export async function fetchTitleDetails(id: string, scope: string) {
  const detail = await titleDetails.load(scope, id);
  if (!detail) throw new ApiError(t("This download option is no longer available."), 404);
  return detail;
}

export function useTitleDetails(
  gameId: string | null, game: Game | undefined, system: System | null, available: boolean,
  /** Changes when PSPKG discovery lists new provider sources for the game. */
  sourceRevision = "",
) {
  const anchorKey = useMemo(() => {
    if (!game || !system?.paired) return "";
    const packaged = game.releases.filter(r => r.catalogueOnly);
    const anchors = packaged.length ? packaged : game.addonId ? [] : game.releases.slice(0, 1);
    return anchors.length ? JSON.stringify(anchors.map(r => [r.id, r.gameId, gamePlatform(r)])) : "";
  }, [game, system?.paired]);
  const scope = metadataScope(system);
  const publication = metadataScope(system, false);
  const session = apiSessionRevision();
  const key = anchorKey ? JSON.stringify([anchorKey, scope]) : "";
  const [snapshot, setSnapshot] = useState<{
    key: string; publication: string; anchorKey: string;
    gameId: string | null; session: number; data?: TitleDetails; error?: string;
  }>();
  useEffect(() => {
    if (!key) {
      setSnapshot(undefined);
      return;
    }
    if (!available) return;
    const anchors: [string, string, PlayStationPlatform][] = JSON.parse(anchorKey);
    let live = true;
    let timer: ReturnType<typeof setTimeout> | undefined;
    async function load(delay: number) {
      const results = await Promise.allSettled(anchors.map(async ([id, anchorGameId, platform]) => {
        const title = await fetchTitleDetails(id, scope);
        return {
          ...title,
          pspkg: (title.pspkgIndexed ? title.pspkg : []).map(listing => ({
            ...listing,
            gameId: listing.gameId || anchorGameId,
            platform: listing.platform ?? platform,
          })),
        };
      }));
      if (!live) return;
      const retry = results.find(result => result.status === "rejected" &&
        (!(result.reason instanceof ApiError) || result.reason.status >= 500 ||
          result.reason.status === 408 || result.reason.status === 429));
      if (retry?.status === "rejected") {
        const wait = Math.max(delay, (retry.reason instanceof ApiError ? retry.reason.retryAfter ?? 0 : 0) * 1000);
        timer = setTimeout(() => void load(Math.min(delay * 2, 15_000)), wait);
        return;
      }
      const titles = results.flatMap(result => result.status === "fulfilled" ? [result.value] : []);
      if (!titles.length) {
        const error = results[0].status === "rejected" ? results[0].reason : undefined;
        setSnapshot({ key, publication, anchorKey, gameId, session, error: error instanceof Error ? error.message : "" });
        return;
      }
      const { releases: _releases, pspkg: _pspkg, pspkgIndexed: _indexed, ...metadata } =
        titles.find(title => title.keyArt) ??
        titles.find(title => title.thumbnailUrl || title.backgroundUrl || title.playStationRatingCount) ?? titles[0];
      const data: TitleDetails = {
        ...metadata,
        releases: [...new Map(titles.flatMap(title => title.releases).map(row => [row.id, row])).values()],
        pspkg: [...new Map(titles.flatMap(title => title.pspkg).map(row => [row.id, row])).values()],
        pspkgIndexed: titles.some(title => title.pspkgIndexed),
        textLogo: titles.find(title => title.textLogo)?.textLogo,
        insights: titles.reduce<GameInsights | undefined>((insights, title) =>
          mergeInsights(insights, title.insights), undefined),
      };
      setSnapshot(current => ({
        key, publication, anchorKey, gameId, session,
        data: current?.gameId === gameId && current.session === session && current.data
          ? shareSnapshot(current.data, data) : data,
      }));
    }
    void load(1000);
    return () => { live = false; clearTimeout(timer); };
  }, [anchorKey, available, gameId, key, publication, scope, session, sourceRevision]);
  const sameGame = !!key && snapshot?.gameId === gameId && snapshot.session === session;
  const current = sameGame && snapshot.key === key;
  return {
    // Keep the open page populated while the catalogue or service changes.
    data: sameGame ? snapshot.data : undefined,
    error: current ? snapshot.error : undefined,
    loading: available && !!key && !current,
    stale: sameGame && !!snapshot.data &&
      (snapshot.publication !== publication || snapshot.anchorKey !== anchorKey),
  };
}

type ProviderFile = {
  id: string;
  status: string;
  sizeOnly?: boolean;
  mirrorSizeConflict?: boolean;
  sizeBytes: number;
  exact: boolean;
  mirrorCount?: number;
  pending?: boolean;
} & Partial<Pick<Release, "filename" | "filenameHint" | "resolvedVersion" | "format" | "compression" | "provider" |
  "torboxHosts" | "torboxCached" | "torboxSizeBytes" | "torboxPending" | "browserAvailable" |
  "directAvailable" | "sizeEstimateBytes">>;

const providerMetadata = createMetadataCache(async (ids) => {
  const { pending, files } = await api<{ pending: boolean; files: ProviderFile[] }>(
    `/community-metadata?ids=${encodeURIComponent(ids.join(","))}`,
  );
  return new Map(files.map(file => [file.id, { ...file, pending: file.pending ?? pending }]));
}, row => row && !row.pending ? 30 * 1000 : 0, 1024);

const noProviderFiles: Record<string, ProviderFile> = {};

export function useProviderMetadata(ids: string, system: System | null, torboxRevision: number | undefined) {
  const scope = JSON.stringify([metadataScope(system), torboxRevision]);
  const publication = JSON.stringify([metadataScope(system, false), torboxRevision]);
  const [snapshot, setSnapshot] = useState<{ publication: string; files: Record<string, ProviderFile> }>();
  useEffect(() => {
    if (!system?.paired || !ids) return;
    let live = true;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const remaining = [...new Set(ids.split(","))];
    let pending: string[] = [];
    let delay = 1200;
    async function poll() {
      if (!pending.length) pending = remaining.splice(0, METADATA_BATCH_SIZE);
      const rows = await Promise.allSettled(pending.map(id => providerMetadata.load(scope, id)));
      if (!live) return;
      const files: Record<string, ProviderFile> = {};
      pending = pending.filter((id, index) => {
        const row = rows[index];
        if (row.status === "rejected") return true;
        if (row.value) files[id] = row.value;
        return !!row.value?.pending;
      });
      if (Object.keys(files).length) {
        setSnapshot(current => shareSnapshot(current, {
          publication, files: { ...(current?.publication === publication ? current.files : {}), ...files },
        }));
      }
      if (pending.length) {
        timer = setTimeout(() => void poll(), delay);
        delay = Math.min(delay * 2, 4000);
      } else if (remaining.length) {
        delay = 1200;
        void poll();
      }
    }
    void poll();
    return () => { live = false; clearTimeout(timer); };
  }, [ids, publication, scope, system?.paired]);
  return system?.paired && snapshot?.publication === publication ? snapshot.files : noProviderFiles;
}

type CurrentVersion = { version: string; titleId: string };
const currentVersions = new Map<string, { value: CurrentVersion; expires: number }>();

export function useCurrentGameVersion(gameId: string, platform: string, releaseId: string, system: System | null) {
  const key = gameId && system?.paired
    ? JSON.stringify([gameId, platform, releaseId, metadataScope(system, false)]) : "";
  const cached = currentVersions.get(key);
  const [result, setResult] = useState<{ key: string; value: CurrentVersion }>();
  useEffect(() => {
    if (!key) return;
    const recent = currentVersions.get(key);
    if (recent && recent.expires > Date.now()) return;
    const controller = new AbortController();
    const query = new URLSearchParams({ gameId, platform, releaseId, request: freshRequestId() });
    let timer: ReturnType<typeof setTimeout> | undefined;
    async function request(attempt: number) {
      try {
        const result = await api<{ version?: string; titleId?: string; pending?: boolean }>(
          `/game-version?${query}`, undefined, { signal: controller.signal },
        );
        if (controller.signal.aborted) return;
        if (result.version) {
          const value = { version: result.version, titleId: result.titleId ?? "" };
          currentVersions.delete(key);
          currentVersions.set(key, { value, expires: Date.now() + 5 * 60 * 1000 });
          if (currentVersions.size > 128) currentVersions.delete(currentVersions.keys().next().value!);
          setResult({ key, value });
        } else if (result.pending && attempt < 30) timer = setTimeout(() => void request(attempt + 1), 1000);
      } catch (error) {
        if (!controller.signal.aborted && error instanceof ApiError && error.status === 503 && attempt < 2)
          timer = setTimeout(() => void request(attempt + 1), 1000);
      }
    }
    void request(0);
    return () => {
      controller.abort();
      clearTimeout(timer);
    };
  }, [key, gameId, platform, releaseId]);
  if (cached && cached.expires > Date.now()) return cached.value;
  return result?.key === key ? result.value : undefined;
}
