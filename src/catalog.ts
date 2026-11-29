import type { Game, Release } from "./types";
import { gamePlatform } from "./platform";
import { compatibleFirst } from "./firmware";
import { isGameArtwork } from "./artworkRoute";

const datePriority = { atlas: 2, padrino: 1, orbit: 0 };

function mergeMetadata(game: Game, other: Game | Release) {
  const priority = datePriority[game.releaseDateSource ?? "orbit"];
  const otherPriority = datePriority[other.releaseDateSource ?? "orbit"];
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
}

// A curated identity joins regions, sources and formats without guessing from titles.
export function groupGames(releases: Release[]): Game[] {
  const games = new Map<string, Game>();
  for (const release of releases) {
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
