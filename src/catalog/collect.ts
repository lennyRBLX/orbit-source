import { useEffect, useMemo, useState } from "react";
import { api, ApiError, freshRequestId } from "../api";
import { t } from "../i18n";
import { type GameInsights, mergeInsights } from "../insights";
import { gamePlatform, type PlayStationPlatform } from "../platform";
import type { Game, GameDetailMetadata, Release, System } from "../types";
import { mergeGameMetadata } from "./categorize";
import { createMetadataCache, metadataScope, METADATA_BATCH_SIZE } from "./metadataCache";
import { catalogueAnchor } from "./qualify";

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
type MetadataBatch = Map<string, CatalogueMetadata>;
const catalogueMetadata = createMetadataCache(async (ids) => {
  const result = await api<{ games: CatalogueMetadata[] }>(
    `/catalog/metadata?ids=${encodeURIComponent(ids.join(","))}`,
  );
  return new Map(result.games.map(row => [row.id, row]));
}, () => 15 * 60 * 1000, 1024);

export function useCatalogueMetadata(games: Game[], active: boolean, system: System | null, reset: unknown) {
  const batches = useMemo(() => catalogueMetadataBatches(games), [games]);
  const scope = metadataScope(system, false);
  const key = useMemo(() => ({}), [reset, scope, active]);
  const [snapshot, setSnapshot] = useState<{ key: object; batches: Map<string, MetadataBatch> }>();
  const loaded = snapshot?.key === key ? snapshot.batches : undefined;
  const next = active ? batches.find((ids) => ids && !loaded?.has(ids)) : undefined;
  useEffect(() => {
    if (!next) return;
    let live = true;
    const ids = next.split(",");
    const finish = (batch: MetadataBatch) => {
      if (!live) return;
      setSnapshot((current) => {
        const completed = new Map(current?.key === key ? current.batches : undefined);
        completed.set(next, batch);
        return { key, batches: completed };
      });
    };
    // Let consecutive search and filter changes settle. Appending another
    // visible batch leaves the current request in flight.
    const timer = setTimeout(() => {
      void Promise.allSettled(ids.map(id => catalogueMetadata.load(scope, id))).then(results => {
        const rows = new Map<string, CatalogueMetadata>();
        for (const result of results) {
          if (result.status === "fulfilled" && result.value) rows.set(result.value.id, result.value);
        }
        finish(rows);
      });
    }, ids.every(id => catalogueMetadata.peek(scope, id)) ? 0 : 120);
    return () => {
      clearTimeout(timer);
      live = false;
    };
  }, [next, key, scope]);
  return useMemo(() => games.map((game, index) => {
    const anchor = catalogueAnchor(game);
    if (!anchor) return game;
    const ids = batches[Math.floor(index / CATALOG_STEP)];
    const cached = catalogueMetadata.peek(scope, anchor.id);
    const metadata = loaded?.get(ids)?.get(anchor.id) ?? cached?.row;
    if (!metadata) return { ...game, deferCover: !cached && !loaded?.has(ids) };
    const result = { ...game };
    mergeGameMetadata(result, {
      ...anchor,
      ...metadata,
    });
    result.cover = metadata.cover || game.cover;
    result.insights = mergeInsights(metadata.insights, game.insights);
    result.genre = metadata.genre ?? game.genre;
    result.tagline = metadata.tagline ?? game.tagline;
    result.description = metadata.description ?? game.description;
    result.publisher = metadata.publisher ?? game.publisher;
    return result;
  }), [games, batches, loaded, scope]);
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

export function useTitleDetails(game: Game | undefined, system: System | null) {
  const anchors = useMemo(() => {
    if (!game || !system?.paired) return [];
    const packaged = game.releases.filter(r => r.catalogueOnly);
    if (packaged.length) return packaged;
    return game.addonId ? [] : game.releases.slice(0, 1);
  }, [game, system?.paired]);
  const scope = metadataScope(system);
  const key = anchors.length ? JSON.stringify([anchors.map(row => row.id), scope]) : "";
  const [snapshot, setSnapshot] = useState<{ key: string; data?: TitleDetails; error?: string }>();
  useEffect(() => {
    if (!anchors.length) {
      setSnapshot(undefined);
      return;
    }
    let live = true;
    void Promise.allSettled(anchors.map(async anchor => {
      const title = await fetchTitleDetails(anchor.id, scope);
      return {
        ...title,
        pspkg: (title.pspkgIndexed ? title.pspkg : []).map(listing => ({
          ...listing,
          gameId: listing.gameId || anchor.gameId,
          platform: listing.platform ?? gamePlatform(anchor),
        })),
      };
    }
    )).then(results => {
      if (!live) return;
      const titles = results.flatMap(result => result.status === "fulfilled" ? [result.value] : []);
      if (!titles.length) {
        const error = results[0].status === "rejected" ? results[0].reason : undefined;
        setSnapshot({ key, error: error instanceof Error ? error.message : "" });
        return;
      }
      const { releases: _releases, pspkg: _pspkg, pspkgIndexed: _indexed, ...metadata } =
        titles.find(title => title.keyArt) ??
        titles.find(title => title.thumbnailUrl || title.backgroundUrl || title.playStationRatingCount) ?? titles[0];
      setSnapshot({ key, data: {
        ...metadata,
        releases: [...new Map(titles.flatMap(title => title.releases).map(row => [row.id, row])).values()],
        pspkg: [...new Map(titles.flatMap(title => title.pspkg).map(row => [row.id, row])).values()],
        pspkgIndexed: titles.some(title => title.pspkgIndexed),
        textLogo: titles.find(title => title.textLogo)?.textLogo,
        insights: titles.reduce<GameInsights | undefined>((insights, title) =>
          mergeInsights(insights, title.insights), undefined),
      }});
    });
    return () => { live = false; };
  }, [anchors, key, scope]);
  return {
    data: snapshot?.key === key ? snapshot?.data : undefined,
    error: snapshot?.key === key ? snapshot.error : undefined,
    loading: !!key && snapshot?.key !== key,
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

export function useProviderMetadata(ids: string, system: System | null, torboxRevision: number | undefined) {
  const scope = JSON.stringify([metadataScope(system), torboxRevision]);
  const [snapshot, setSnapshot] = useState<{ scope: string; files: Record<string, ProviderFile> }>();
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
        setSnapshot(current => ({ scope, files: { ...(current?.scope === scope ? current.files : {}), ...files } }));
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
  }, [ids, scope, system?.paired]);
  return system?.paired && snapshot?.scope === scope ? snapshot.files : {};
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
