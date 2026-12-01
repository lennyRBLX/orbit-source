import { isGameArtwork } from "../artworkRoute";
import { compatibleFirst } from "../firmware";
import { mergeInsights } from "../insights";
import { gamePlatform } from "../platform";
import type { Game, Release } from "../types";

const datePriority = { atlas: 2, padrino: 1, orbit: 0 };

function catalogueTitle(title: string) {
  return title.normalize("NFC").replace(/[®™]/g, "").trim().replace(/\s+/g, " ").toLowerCase();
}

function withoutDownload(release: Release) {
  return release.catalogueOnly && release.downloadCount === 0 && !release.pspkgIndexCount;
}

function supportedGameReleases(releases: Release[]) {
  const ps4WithDownloads = new Set<string>();
  for (const release of releases) {
    if (!release.addonId && !release.homebrew && gamePlatform(release) === "ps4" && !withoutDownload(release)) {
      ps4WithDownloads.add(`id:${release.gameId}`);
      const title = catalogueTitle(release.title);
      if (title) ps4WithDownloads.add(`title:${title}`);
    }
  }
  return releases.filter(release => {
    if (release.addonId || release.homebrew || !withoutDownload(release)) return true;
    // Package indexes are actionable download sources, just like direct links.
    // Keep a PS5 catalogue entry without downloads only if there is no PS4 option.
    return gamePlatform(release) === "ps5" && !ps4WithDownloads.has(`id:${release.gameId}`) &&
      !ps4WithDownloads.has(`title:${catalogueTitle(release.title)}`);
  });
}

export function mergeGameMetadata(game: Game, other: Game | Release) {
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
  game.textLogo ||= other.textLogo;
  game.themeColor ||= other.themeColor;
  game.coverFallback ||= (other.cover !== game.cover && other.cover) || other.coverFallback;
  game.heroFallback ||= (other.hero !== game.hero && other.hero) || other.heroFallback;
  game.insights = mergeInsights(game.insights, other.insights);
  if (other.releaseRegions?.length)
    game.releaseRegions = [...new Set([...(game.releaseRegions ?? []), ...other.releaseRegions])];
  if (other.playStationStoreCountries?.length)
    game.playStationStoreCountries = [...new Set([...(game.playStationStoreCountries ?? []), ...other.playStationStoreCountries])];
  if (other.collections?.length)
    game.collections = [...new Set([...(game.collections ?? []), ...other.collections])];
}

// A curated identity joins regions, sources and formats without guessing from titles.
export function groupGames(releases: Release[]): Game[] {
  const games = new Map<string, Game>();
  for (const row of supportedGameReleases(releases)) {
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
        textLogo: release.textLogo,
        themeColor: release.themeColor,
        coverFallback: release.coverFallback,
        heroFallback: release.heroFallback,
        artworkLayout: release.artworkLayout,
        publisher: release.publisher,
        releaseDate: release.releaseDate,
        releaseDateSource: release.releaseDateSource,
        addedAt: release.addedAt ?? null,
        newOnOrbitRank: release.newOnOrbitRank,
        insights: release.insights,
        releaseRegions: release.releaseRegions,
        playStationStoreCountries: release.playStationStoreCountries,
        collections: release.collections,
        releases: [],
      };
      games.set(game.id, game);
    } else mergeGameMetadata(game, release);
    game.releases.push(release);
  }
  for (const game of games.values()) game.releases = compatibleFirst(game.releases);
  return [...games.values()];
}

// Regional and platform variants can have different game IDs. Keep the first
// card and retain the original releases so searches and downloads still
// address each copy.
export function groupBrowseGames(games: Game[]) {
  const groups = new Map<string, Game[]>();
  for (const game of games) {
    const title = catalogueTitle(game.title);
    const key = title && !game.addonId && !game.homebrew ? `title:${title}` : `id:${game.id}`;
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
      if (game !== first) {
        mergeGameMetadata(card, game);
        if (game.addedAt && (!card.addedAt || game.addedAt > card.addedAt)) card.addedAt = game.addedAt;
        if (game.newOnOrbitRank != null && (card.newOnOrbitRank == null || game.newOnOrbitRank < card.newOnOrbitRank))
          card.newOnOrbitRank = game.newOnOrbitRank;
      }
      byId.set(game.id, card);
    }
    return card;
  });
  return { games: cards, byId };
}
