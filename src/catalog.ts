import { useEffect, useMemo, useState } from "react";
import { api, ApiError, freshRequestId } from "./api";
import type { Game, Release, System } from "./types";
import { gamePlatform } from "./platform";
import { compatibleFirst } from "./firmware";
import { isGameArtwork } from "./artworkRoute";

const datePriority = { atlas: 2, padrino: 1, orbit: 0 };

function mergeMetadata(game: Game, other: Game | Release) {
  const priority = datePriority[game.releaseDateSource ?? "orbit"] ?? datePriority.orbit;
  const otherPriority = datePriority[other.releaseDateSource ?? "orbit"] ?? datePriority.orbit;
  // A card spanning regions uses the first launch day from the best source.
  if (other.releaseDate && (!game.releaseDate || otherPriority > priority ||
      (otherPriority === priority && other.releaseDate < game.releaseDate))) {
    game.releaseDate = other.releaseDate;
    game.releaseDateSource = other.releaseDateSource;
  }
  if (!game.cover || (isGameArtwork(game.cover) && other.cover?.startsWith("https://"))) game.cover = other.cover;
  if (!game.hero && other.hero) {
    game.hero = other.hero;
    game.artworkLayout = other.artworkLayout;
  }
  if (!game.thumbnail || (isGameArtwork(game.thumbnail) && other.thumbnail?.startsWith("https://")))
    game.thumbnail = other.thumbnail;
  game.coverFallback ||= (other.cover !== game.cover && other.cover) || other.coverFallback;
  game.heroFallback ||= (other.hero !== game.hero && other.hero) || other.heroFallback;
  if (other.collections?.length)
    game.collections = [...new Set([...(game.collections ?? []), ...other.collections])];
}

// A curated identity joins regions, sources and formats without guessing from titles.
export function groupGames(releases: Release[]): Game[] {
  const games = new Map<string, Game>();
  for (const row of releases) {
    const release = row.catalogueOnly ? {
      ...row,
      sizeBytes: row.sizeBytes ?? 0,
      provider: row.provider ?? "Community catalogues",
      cover: row.cover ?? "",
      hero: row.hero ?? "",
      filename: row.filename ?? "",
      artworkLayout: row.artworkLayout ?? "ambient",
    } as Release : row;
    let game = games.get(release.gameId);
    if (!game) {
      game = {
        id: release.gameId,
        addonId: release.addonId, baseGameId: release.baseGameId,
        baseGameTitle: release.baseGameTitle, addonType: release.addonType,
        contents: release.contents,

        platform: gamePlatform(release),
        homebrew: release.homebrew,
        title: release.title,
        genre: release.genre,
        tagline: release.tagline,
        description: release.description,
        cover: release.cover,
        hero: release.hero,
        thumbnail: release.thumbnail,
        coverFallback: release.coverFallback,
        heroFallback: release.heroFallback,
        artworkLayout: release.artworkLayout,
        publisher: release.publisher,
        releaseDate: release.releaseDate,
        releaseDateSource: release.releaseDateSource,
        addedAt: release.addedAt ?? null,
        newOnOrbitRank: release.newOnOrbitRank,
        insights: release.insights,
        collections: release.collections,
        releases: [],
      };
      games.set(game.id, game);
    } else mergeMetadata(game, release);
    game.releases.push(release);
  }
  for (const game of games.values()) game.releases = compatibleFirst(game.releases);
  return [...games.values()];
}

// Community catalogues can give each regional copy its own game ID. Keep the
// first card (the service lists curated games first) and retain the original
// releases so title-ID searches and download actions still address each copy.
export function groupBrowseGames(games: Game[]) {
  const groups = new Map<string, Game[]>();
  for (const game of games) {
    const title = game.title.normalize("NFC").replace(/[®™]/g, "").trim().replace(/\s+/g, " ").toLowerCase();
    const key = title ? `${gamePlatform(game)}:${title}` : `id:${game.id}`;
    const group = groups.get(key);
    if (group) group.push(game);
    else groups.set(key, [game]);
  }

  const byId = new Map<string, Game>();
  const cards = Array.from(groups.values(), (group) => {
    const first = group[0];
    const card = group.length === 1 ? first : {
      ...first,
      genre: [...new Set(group.map((game) => game.genre).filter(Boolean))].join(" / ") || null,
      releases: compatibleFirst(group.flatMap((game) => game.releases)),
    };
    for (const game of group) {
      if (game !== first) mergeMetadata(card, game);
      byId.set(game.id, card);
    }
    return card;
  });
  return { games: cards, byId };
}

export function catalogueAnchor(game?: Game, platform?: string) {
  const releases = game?.releases;
  return releases?.find(r => r.catalogueOnly && gamePlatform(r) === platform) ??
    releases?.find(r => r.catalogueOnly);
}

export function pageMetadataIds(games: Game[]) {
  return [...new Set(games.flatMap(game => {
    const id = catalogueAnchor(game)?.id;
    return id ? [id] : [];
  }))].join(",");
}

type CatalogueMetadata = Partial<Release> & Pick<Release, "id">;
const emptyMetadata = new Map<string, CatalogueMetadata>();

export function useCatalogueMetadata(games: Game[], active: boolean, system: System | null) {
  const ids = useMemo(() => active ? pageMetadataIds(games) : "", [active, games]);
  const key = ids && JSON.stringify([ids, system?.instanceId, system?.catalogueRevision]);
  const [snapshot, setSnapshot] = useState<{ key: string; games: Map<string, CatalogueMetadata> }>();
  useEffect(() => {
    if (!ids) {
      setSnapshot(undefined);
      return;
    }
    const controller = new AbortController();
    // Yield to consecutive page changes before issuing a new batch.
    const frame = requestAnimationFrame(() => {
      void api<{ games: CatalogueMetadata[] }>(
        `/catalog/metadata?ids=${encodeURIComponent(ids)}`, undefined, { signal: controller.signal },
      ).then(result => {
        if (!controller.signal.aborted) setSnapshot({ key, games: new Map(result.games.map(row => [row.id, row])) });
      }).catch(() => {
        if (!controller.signal.aborted) setSnapshot({ key, games: emptyMetadata });
      });
    });
    return () => {
      cancelAnimationFrame(frame);
      controller.abort();
    };
  }, [ids, key]);
  return useMemo(() => !active ? games : games.map(game => {
    const anchor = catalogueAnchor(game);
    if (!anchor) return game;
    const metadata = snapshot?.key === key ? snapshot.games.get(anchor.id) : undefined;
    if (!metadata) return { ...game, deferCover: snapshot?.key !== key };
    const result = { ...game };
    mergeMetadata(result, {
      ...anchor,
      ...metadata,
    });
    result.cover = metadata.cover || game.cover;
    result.insights = metadata.insights ?? game.insights;
    result.genre = metadata.genre ?? game.genre;
    result.tagline = metadata.tagline ?? game.tagline;
    result.description = metadata.description ?? game.description;
    result.publisher = metadata.publisher ?? game.publisher;
    return result;
  }), [active, games, snapshot, key]);
}

export type TitleDetails = {
  releases: Release[];
  pspkg: { id: string; title: string; titleIdMatch: boolean }[];
  pspkgIndexed: boolean;
  thumbnailUrls?: string[];
};

export function fetchTitleDetails(id: string, signal: AbortSignal) {
  return api<TitleDetails>(`/community-title?release=${encodeURIComponent(id)}`, undefined, { signal });
}

export function useTitleDetails(game: Game | undefined, system: System | null, platform?: string) {
  const ids = useMemo(() => {
    if (!game || !system?.paired) return "";
    const packaged = game.releases.filter(r => r.catalogueOnly);
    if (packaged.length) {
      const relevant = platform ? packaged.filter(r => gamePlatform(r) === platform) : packaged;
      return (relevant.length ? relevant : packaged).map(r => r.id).join(",");
    }
    return !game.addonId ? game.releases[0]?.id || "" : "";
  }, [game, platform, system?.paired]);
  const key = ids && JSON.stringify([ids, system?.instanceId, system?.catalogueRevision, system?.remoteGeneration]);
  const [snapshot, setSnapshot] = useState<{ ids: string; key: string; data?: TitleDetails; error?: string }>();
  useEffect(() => {
    if (!ids) {
      setSnapshot(undefined);
      return;
    }
    const controller = new AbortController();
    void Promise.allSettled(ids.split(",").map(id =>
      fetchTitleDetails(id, controller.signal)
    )).then(results => {
      if (controller.signal.aborted) return;
      const titles = results.flatMap(result => result.status === "fulfilled" ? [result.value] : []);
      if (!titles.length) {
        const error = results[0].status === "rejected" ? results[0].reason : undefined;
        setSnapshot({ ids, key, error: error instanceof Error ? error.message : "" });
        return;
      }
      setSnapshot({ ids, key, data: {
        releases: [...new Map(titles.flatMap(title => title.releases).map(row => [row.id, row])).values()],
        pspkg: [...new Map(titles.flatMap(title => title.pspkg).map(row => [row.id, row])).values()],
        pspkgIndexed: titles.some(title => title.pspkgIndexed),
        thumbnailUrls: titles.find(title => title.thumbnailUrls?.length)?.thumbnailUrls,
      }});
    });
    return () => controller.abort();
  }, [ids, key]);
  return {
    data: snapshot?.ids === ids ? snapshot.data : undefined,
    error: snapshot?.key === key ? snapshot.error : undefined,
    loading: !!ids && snapshot?.key !== key,
  };
}

export function useCurrentGameVersion(gameId: string, platform: string, releaseId: string, system: System | null) {
  const key = gameId && system?.paired ? JSON.stringify([gameId, platform, releaseId, system.instanceId]) : "";
  const [result, setResult] = useState<{ key: string; version: string; titleId: string }>();
  useEffect(() => {
    if (!key) return;
    const controller = new AbortController();
    const query = new URLSearchParams({ gameId, platform, releaseId, request: freshRequestId() });
    let timer: ReturnType<typeof setTimeout> | undefined;
    async function request(attempt: number) {
      try {
        const result = await api<{ version?: string; titleId?: string; pending?: boolean }>(
          `/game-version?${query}`, undefined, { signal: controller.signal },
        );
        if (controller.signal.aborted) return;
        if (result.version) setResult({ key, version: result.version, titleId: result.titleId ?? "" });
        else if (result.pending && attempt < 30) timer = setTimeout(() => void request(attempt + 1), 1000);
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
  return result?.key === key ? result : undefined;
}
