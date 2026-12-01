import { matchesInsights, compareKnown, playtime } from "../insights";
import type { Game, Release } from "../types";
import { gamePlatform } from "../platform";

export function catalogueAnchor(game?: Game, platform?: string) {
  const releases = game?.releases;
  return releases?.find(r => r.catalogueOnly && gamePlatform(r) === platform) ??
    releases?.find(r => r.catalogueOnly);
}
// Browse exposes catalogue tags that have a translated label in this build.
export const TAGS: Record<string, string> = {
  exclusive: /* i18n */ "PlayStation exclusive",
  "local-coop": /* i18n */ "Local co-op",
  "split-screen": /* i18n */ "Split-screen",
  "open-world": /* i18n */ "Open world",
  "story-driven": /* i18n */ "Story-driven",
  soulslike: /* i18n */ "Soulslike",
  "psvr-supported": /* i18n */ "PSVR supported",
  "psvr2-supported": /* i18n */ "PSVR2 supported",
  "turn-based": /* i18n */ "Turn-based",
};
// The labelled tags the given games carry, in TAGS order.
export function catalogueTags(games: Game[]): string[] {
  const present = new Set<string>();
  for (const game of games)
    for (const release of game.releases)
      for (const tag of release.tags || []) present.add(tag);
  return Object.keys(TAGS).filter((tag) => present.has(tag));
}
// Split only the catalogue's separator: Driving/Racing and Music/Rhythm are single genres.
const GENRE_ALIASES: Record<string, string> = {
  Sports: "Sport", Simulator: "Simulation", Racing: "Driving/Racing", Driving: "Driving/Racing", "Racing/Driving": "Driving/Racing",
  RPG: "Role Playing Games", "Role-playing": "Role Playing Games", "Role Playing Game (RPG)": "Role Playing Games",
  "ストラテジー": "Strategy", "シミュレーター": "Simulation",
};
// " / " separates genres, and a few catalogue rows use commas ("Action,Horror"). A bare slash
// stays: Driving/Racing and Music/Rhythm are single genres.
export const GENRE_SEPARATOR = / \/ |,/;
export function gameGenres(genre?: string | null): string[] {
  return [...new Set((genre || "").split(GENRE_SEPARATOR).map((part) => part.trim()).filter(Boolean).map((part) => GENRE_ALIASES[part] || part))];
}
export function catalogueGenres(games: Game[]): string[] {
  // Use the full catalogue, so search and other filters never remove choices.
  const counts = new Map<string, number>();
  for (const game of games)
    for (const genre of gameGenres(game.genre))
      counts.set(genre, (counts.get(genre) || 0) + 1);
  return [...counts].filter(([, count]) => count >= 10).map(([genre]) => genre).sort();
}
export function catalogueFranchises(games: Game[]): string[] {
  const names = new Set<string>();
  for (const game of games)
    for (const name of game.collections ?? []) names.add(name);
  return [...names].sort((a, b) => a.localeCompare(b));
}

export interface BrowseFilters {
  query: string;
  addonType?: string;
  franchise: string;
  // Any of these; none for all.
  source: string[];
  format: string[];
  tags: string[]; // any of them
  genres: string[]; // any of them, using the game's detail metadata
  region: string;
  platform: string;
  size: string;
  collection: "all" | "favorites";
  // Leaves out games installed on the PS5 or on one of its drives (Library).
  hideInstalled: boolean;
  sort: string;
  minimumScore?: string;
  playtimeRange?: string;
  playStyle?: string;
}
export const defaultFilters: BrowseFilters = {
  query: "",
  source: [],
  franchise: "",
  format: [],
  tags: [],
  genres: [],
  region: "",
  platform: "",
  size: "",
  collection: "all",
  hideInstalled: false,
  sort: "release",
  minimumScore: "", playtimeRange: "", playStyle: "main",
};
// Insert after existing ties so a cutoff preserves catalogue order.
function keepFirst<T>(list: T[], item: T, limit: number, compare: (a: T, b: T) => number) {
  if (list.length === limit) {
    if (compare(item, list[limit - 1]) >= 0) return;
    list.pop();
  }
  let left = 0, right = list.length;
  while (left < right) {
    const mid = (left + right) >>> 1;
    if (compare(item, list[mid]) < 0) right = mid;
    else left = mid + 1;
  }
  list.splice(left, 0, item);
}

const byReleaseDate = (a: Game, b: Game) =>
  (b.releaseDate || "").localeCompare(a.releaseDate || "") || a.title.localeCompare(b.title);
const byRank = (a: Game, b: Game) =>
  a.newOnOrbitRank! - b.newOnOrbitRank! || a.title.localeCompare(b.title);
type RecentGame = { game: Game; added: number };
const byAdded = (a: RecentGame, b: RecentGame) => b.added - a.added || byReleaseDate(a.game, b.game);

export function discoverRows(games: Game[], today: string) {
  const pinned: Game[] = [];
  for (const game of games) {
    if (Number.isInteger(game.newOnOrbitRank) && game.newOnOrbitRank! > 0 && game.newOnOrbitRank! <= 100)
      keepFirst(pinned, game, 40, byRank);
  }
  const selected = new Set(pinned.map((game) => game.id));
  const latestGames: Game[] = [];
  for (const game of games) {
    if (game.releaseDate && game.releaseDate <= today && !selected.has(game.id))
      keepFirst(latestGames, game, 20, byReleaseDate);
  }
  for (const game of latestGames) selected.add(game.id);
  const recent: RecentGame[] = [];
  const remaining = 40 - pinned.length;
  if (remaining) {
    for (const game of games) {
      if (!game.addedAt || selected.has(game.id)) continue;
      const added = Date.parse(game.addedAt);
      if (Number.isFinite(added)) keepFirst(recent, {game, added}, remaining, byAdded);
    }
  }
  return { latestGames, newlyAdded: pinned.concat(recent.map(({game}) => game).sort(byReleaseDate)) };
}
// Source's "TorBox available" choice: options from the sources TorBox can download right now,
// as a game page shows them (torbox: those sourceIds; none while TorBox isn't connected).
export const TORBOX_SOURCE = "torbox";
function hasTorboxHost(host: string, hosts: ReadonlySet<string>) {
  if (hosts.has(host)) return true;
  for (let dot = host.indexOf("."); dot !== -1; dot = host.indexOf(".", dot + 1))
    if (hosts.has(host.slice(dot + 1))) return true;
  return false;
}
export const releaseHasTorboxHost = (r: Release, hosts: ReadonlySet<string>) =>
  (r.downloadHosts ?? r.torboxHosts ?? [r.torboxHost || r.sourceId]).some(host => hasTorboxHost(host, hosts));

const sizeBuckets: Record<string, number> = { small: 1, medium: 2, large: 4, huge: 8 };
type DownloadFacet = NonNullable<Release["downloadFacets"]>[number];
function facetMatches([format, compression, sourceId, host, buckets]: DownloadFacet,
    filters: BrowseFilters, torbox: ReadonlySet<string>, formats: string[]) {
  return (!filters.source.length || filters.source.includes(sourceId) ||
      (filters.source.includes(TORBOX_SOURCE) && hasTorboxHost(host, torbox))) &&
    (!formats.length || formats.some(value => format === value || compression.toUpperCase() === value.toUpperCase())) &&
    (!filters.size || (buckets & sizeBuckets[filters.size]) !== 0);
}
// installed: the IDs of games in the PS5's Library, for hideInstalled.
// A download option matches when it passes every filter that applies to options; a game shows
// in Browse when one of its options does.
const noHosts: ReadonlySet<string> = new Set();
export const browseSize = (r: Release) => r.sizeBytes || (r.catalogueOnly ? r.sizeEstimateBytes || 0 : 0);
export const regionChoices = ["USA", "EUR", "JPN", "ASIA", "KOR", "CHN", "WORLD"] as const;

function releaseRegions(release: Release): readonly string[] {
  // Browse rows describe the whole catalogue entry. A download can have its own region.
  if (release.catalogueOnly && release.releaseRegions?.length) return release.releaseRegions;
  return release.region ? [release.region] : release.releaseRegions ?? [];
}

function matchesRegion(regions: readonly string[], region: string) {
  if (region === "unknown") return regions.length === 0;
  return regions.includes(region) || regions.includes("WORLD") ||
    (region === "ASIA" && (regions.includes("KOR") || regions.includes("CHN")));
}

export function releaseMatches(r: Release, filters: BrowseFilters, torbox = noHosts, formats = downloadFormats(filters.format)) {
  if (filters.platform && (r.homebrew ? "homebrew" : gamePlatform(r)) !== filters.platform) return false;
  if (filters.region && !matchesRegion(releaseRegions(r), filters.region)) return false;
  if (r.downloadFacets && (filters.source.length || formats.length || filters.size))
    return r.downloadFacets.some(facet => facetMatches(facet, filters, torbox, formats));
  if (filters.source.length && !(r.downloadSources ?? [r.sourceId]).some(source => filters.source.includes(source)) &&
      !(filters.source.includes(TORBOX_SOURCE) &&
        releaseHasTorboxHost(r, torbox)))
    return false;
  if (formats.length && !formats.some(format => matchesDownloadFormat(r, format))) return false;
  const size = browseSize(r);
  return !filters.size || (size > 0 && sizeBucket(size) === filters.size);
}
export const releaseFormat = (r: Release) =>
  r.assetCompression === "ZSTD" ? "ZSTD" : r.contentFormat === "LZ4" ? "LZ4" : r.format;

export const DOWNLOAD_FORMATS: Record<string, string> = {
  FFPFSC: "FFPFSC",
  FFPFS: "FFPFS",
  FFPKG: "FFPKG",
  exFAT: "exFAT",
  PKG: "PKG",
  FPKG: "FPKG",
  "Game folder": /* i18n */ "Game folder",
  LZ4: "LZ4",
  ZSTD: "ZSTD",
  ZIP: "ZIP",
  RAR: "RAR",
  "7z": "7z",
};
export const matchesDownloadFormat = (release: Release, format: string) =>
  (release.downloadFormats ?? [releaseFormat(release), release.compression]).some(
    candidate => candidate?.toUpperCase() === format.toUpperCase(),
  );
const knownFormats = new Set(Object.keys(DOWNLOAD_FORMATS));
const compressionFormats = new Map([...knownFormats].map((format) => [format.toUpperCase(), format]));
export const downloadFormats = (values: readonly string[] = []) =>
  values.filter((value) => knownFormats.has(value));
// Any filter that narrows the options, not just the games.
export const filtersOptions = (filters: BrowseFilters, formats = downloadFormats(filters.format)) =>
  !!(filters.platform || filters.source.length || formats.length || filters.region || filters.size);

// The filters a Browse dropdown can count: one value each, or several (any of them).
export type CountedFilter = "platform" | "franchise" | "region" | "size" | "addonType" | "hideInstalled" | "source" | "format" | "tags" | "genres" | "minimumScore" | "playtimeRange";
// How many games each choice of one filter would show, with the other filters and the search
// as they are. A multiple-choice filter counts each choice on its own; "" is its "All …" choice.
export function choiceCounts(
  games: Game[],
  filters: BrowseFilters,
  favorites: ReadonlySet<string>,
  installed: ReadonlySet<string>,
  key: CountedFilter,
  values: string[],
  torbox: ReadonlySet<string> = noHosts,
): Map<string, number> {
  const multiple = key === "source" || key === "format" || key === "tags" || key === "genres";
  const base = { ...filters, [key]: multiple ? [] : key === "hideInstalled" ? false : "" };
  const matchesGame = gameMatcher(base, favorites, installed);
  const matchesOption = releaseMatcher(base, torbox);
  const baseFormats = downloadFormats(base.format);
  const counts = new Map(values.map((value) => [value, 0]));
  const seen = new Set<string>();
  const count = (value: string) => {
    if (!seen.has(value) && counts.has(value)) {
      seen.add(value);
      counts.set(value, counts.get(value)! + 1);
    }
  };

  for (const game of games) {
    if (!matchesGame(game)) continue;
    seen.clear();
    let eligible = false;
    for (const r of game.releases) {
      if (matchesOption && !matchesOption(r)) continue;
      eligible = true;
      if (key === "platform") count(r.homebrew ? "homebrew" : gamePlatform(r));
      else if (key === "region") {
        const regions = releaseRegions(r);
        for (const region of values)
          if (region && matchesRegion(regions, region)) count(region);
      }
      else if (r.downloadFacets && (key === "source" || key === "size" || key === "format")) {
        for (const facet of r.downloadFacets) {
          if (!facetMatches(facet, base, torbox, baseFormats)) continue;
          const [format, compression, source, host, buckets] = facet;
          if (key === "source") {
            count(source);
            if (counts.has(TORBOX_SOURCE) && hasTorboxHost(host, torbox)) count(TORBOX_SOURCE);
          } else if (key === "size") {
            for (const [bucket, mask] of Object.entries(sizeBuckets))
              if (buckets & mask) count(bucket);
          } else {
            count(format);
            const archive = compressionFormats.get(compression.toUpperCase());
            if (archive) count(archive);
          }
        }
      }
      else if (key === "source") {
        for (const source of r.downloadSources ?? [r.sourceId]) count(source);
        if (counts.has(TORBOX_SOURCE) && releaseHasTorboxHost(r, torbox)) count(TORBOX_SOURCE);
      } else if (key === "size") {
        const size = browseSize(r);
        if (size > 0) count(sizeBucket(size));
      } else if (key === "format") {
        for (const embedded of r.downloadFormats ?? [releaseFormat(r), r.compression]) {
          const format = embedded && compressionFormats.get(embedded.toUpperCase());
          if (format) count(format);
        }
      } else break; // Game-level choices only need one eligible release.
    }
    if (!eligible) continue;
    count("");
    if (key === "tags") {
      for (const r of game.releases) for (const tag of r.tags || []) count(tag);
    } else if (key === "franchise") {
      for (const franchise of game.collections ?? []) count(franchise);
    } else if (key === "genres") {
      for (const genre of gameGenres(game.genre)) count(genre);
    } else if (key === "addonType") {
      if (game.addonType) count(game.addonType);
    } else if (key === "hideInstalled") {
      if (!installed.has(game.id)) count("hide");
    } else if (key === "minimumScore" || key === "playtimeRange") {
      for (const value of values) {
        if (matchesInsights(game.insights, key === "minimumScore" ? value : "",
            key === "playtimeRange" ? value : "", filters.playStyle)) count(value);
      }
    }
  }
  return counts;
}

function sizeBucket(bytes: number) {
  return bytes < 10e9 ? "small" : bytes < 50e9 ? "medium" : bytes < 100e9 ? "large" : "huge";
}

// groupGames replaces game objects on catalogue refresh. Keep at most one
// search string per live game, built only once the catalogue is searched.
const searchText = new WeakMap<Game, string>();
function searchableText(game: Game) {
  let text = searchText.get(game);
  if (text === undefined) {
    const titles = new Set(game.releases.map((r) => r.title));
    const titleIds = new Set(game.releases.flatMap(r => r.titleIds ?? [r.titleId]));
    text = `${game.title} ${game.baseGameTitle || ""} ${[...titleIds].join(" ")} ${[...titles].join(" ")}`.toLowerCase();
    searchText.set(game, text);
  }
  return text;
}

export function searchGames(games: Game[], text: string): Game[] {
  const query = text.trim().toLowerCase();
  return query ? games.filter((game) => searchableText(game).includes(query)) : games;
}

function gameMatcher(filters: BrowseFilters, favorites: ReadonlySet<string>, installed: ReadonlySet<string>) {
  const query = filters.query.trim().toLowerCase();
  return (game: Game) => {
    if (query && !searchableText(game).includes(query)) return false;
    if (filters.collection === "favorites" && !favorites.has(game.id)) return false;
    if (filters.hideInstalled && installed.has(game.id)) return false;
    if (filters.addonType && game.addonType !== filters.addonType) return false;
    if (filters.franchise && !game.collections?.includes(filters.franchise)) return false;
    if ((filters.minimumScore || filters.playtimeRange) &&
        !matchesInsights(game.insights, filters.minimumScore, filters.playtimeRange, filters.playStyle)) return false;
    if (filters.tags.length && !game.releases.some((r) => r.tags?.some((tag) => filters.tags.includes(tag)))) return false;
    return !filters.genres?.length || gameGenres(game.genre).some((genre) => filters.genres.includes(genre));
  };
}

function releaseMatcher(filters: BrowseFilters, torbox: ReadonlySet<string>) {
  const formats = downloadFormats(filters.format);
  if (!filtersOptions(filters, formats)) return undefined;
  return (release: Release) => releaseMatches(release, filters, torbox, formats);
}

export function browseGames(
  games: Game[],
  filters: BrowseFilters,
  favorites: ReadonlySet<string>,
  installed: ReadonlySet<string> = new Set(),
  torbox: ReadonlySet<string> = noHosts,
): Game[] {
  const matchesGame = gameMatcher(filters, favorites, installed);
  const matchesOption = releaseMatcher(filters, torbox);
  const sizes = filters.sort === "size" || filters.sort === "size-desc" ? new Map<Game, number>() : null;
  const matches: Game[] = [];
  for (const game of games) {
    if (!game.releases.length || !matchesGame(game)) continue;
    if (sizes) {
      let smallest: number | undefined;
      for (const r of game.releases) {
        if (!matchesOption || matchesOption(r))
          smallest = smallest === undefined ? browseSize(r) : Math.min(smallest, browseSize(r));
      }
      if (smallest === undefined) continue;
      sizes.set(game, smallest);
    } else if (matchesOption && !game.releases.some(matchesOption)) continue;
    matches.push(game);
  }

  const today = filters.sort === "release" ? new Date().toISOString().slice(0, 10) : "";
  return matches.sort((a, b) => {
    let order = 0;
    switch (filters.sort) {
      case "score": case "score-desc":
        order = compareKnown(a.insights?.metacritic?.score, b.insights?.metacritic?.score, filters.sort === "score-desc");
        break;
      case "time": case "time-desc":
        order = compareKnown(playtime(a.insights, filters.playStyle), playtime(b.insights, filters.playStyle), filters.sort === "time-desc");
        break;
      case "added": order = (b.addedAt || "").localeCompare(a.addedAt || ""); break;
      case "release": {
        const left = a.releaseDate || "", right = b.releaseDate || "";
        if (!left || !right) order = Number(Boolean(right)) - Number(Boolean(left));
        else if (left > today && right > today) order = left.localeCompare(right);
        else if (left > today || right > today) order = left > today ? 1 : -1;
        else order = right.localeCompare(left);
        break;
      }
      case "size": order = sizes!.get(a)! - sizes!.get(b)!; break;
      case "size-desc": order = sizes!.get(b)! - sizes!.get(a)!; break;
      case "title-desc": return b.title.localeCompare(a.title);
    }
    return order || a.title.localeCompare(b.title);
  });
}
