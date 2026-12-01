import { formatLabel, formatVersion, releaseVersion, torboxSizeAllowed, type Game, type PspkgChoice, type PspkgContentKind, type Release } from "./types";
import { filtersOptions, releaseFormat, releaseHasTorboxHost, releaseMatches, type BrowseFilters } from "./catalog/qualify";
import { gamePlatform, type PlayStationPlatform } from "./platform";

const KEY = "orbit.download-choice.v1";
type Choice = { source: string; format: string };

function lastChoice(): Choice | null {
  try {
    const value = JSON.parse(localStorage.getItem(KEY) || "null");
    return value && typeof value.source === "string" && typeof value.format === "string" ? value : null;
  } catch {
    return null;
  }
}
export function rememberChoice(r: Release) {
  try {
    localStorage.setItem(KEY, JSON.stringify({ source: r.sourceId, format: releaseFormat(r) }));
  } catch {
    // A private window or blocked storage only loses the preference.
  }
}
// Start on an option matching the Browse filters, then prefer TorBox, the last
// source and format, and direct downloads in that order.
// torbox: the sources TorBox can download now.
export function preferredRelease(releases: Release[], filters?: BrowseFilters, last = lastChoice(), torbox?: ReadonlySet<string>): Release {
  const filtered = !!filters && filtersOptions(filters);
  const rank = (r: Release) => {
    const covered = torbox && torboxSizeAllowed(r.torboxSizeBytes) &&
      (!r.providerMissing || r.torboxCached) && releaseHasTorboxHost(r, torbox);
    return [
      filtered && releaseMatches(r, filters!, torbox) ? 0 : 1,
      covered ? (r.torboxCached ? 0 : 1) : 2,
      last && r.sourceId === last.source ? (releaseFormat(r) === last.format ? 0 : 1) : 2,
      r.browserAvailable ? 1 : 0,
    ];
  };
  return releases
    .map((r, i) => ({ r, i, k: rank(r) }))
    .sort((a, b) => a.k[0] - b.k[0] || a.k[1] - b.k[1] || a.k[2] - b.k[2] ||
      a.k[3] - b.k[3] || a.i - b.i)[0].r;
}

const versionOrder = new Intl.Collator("en", { numeric: true, sensitivity: "base" });
const versionKey = (version: string) => /^unknown$/i.test(version)
  ? "" : version.replace(/^(v\d+(?:\.\d+)*?)(?:\.0+)+$/, "$1");

export function isCurrentDownloadVersion(option: Release, current: { titleId: string; version: string } | undefined) {
  if (!current?.titleId || option.titleId !== current.titleId || option.addonId || option.homebrew ||
    (option.pspkgContentKind && option.pspkgContentKind !== "game")) return false;
  const version = versionKey(releaseVersion(option));
  const latest = versionKey(formatVersion(current.version));
  return !!version && !!latest && versionOrder.compare(version, latest) === 0;
}

const torboxRank = (available?: boolean, cached?: boolean) => available ? (cached ? 0 : 1) : 2;

function filenameExtension(filename = "") {
  return filename.slice(filename.lastIndexOf(".")).toLowerCase();
}

function archiveCompression(extension: string) {
  switch (extension) {
    case ".zip": return "zip";
    case ".rar": return "rar";
    case ".7z": return "7z";
  }
}

export function downloadArchiveLabel({ filename }: { filename?: string }) {
  const compression = archiveCompression(filenameExtension(filename));
  return compression ? formatLabel({ format: "Game folder", compression }) : undefined;
}

export function downloadFormatLabel(link: Pick<Release, "filename" | "format" | "compression">) {
  return downloadArchiveLabel(link) ?? formatLabel(link);
}

export function pspkgDownloadOptions(game: Game, listingId: string, links: readonly PspkgChoice[],
  platform: PlayStationPlatform = gamePlatform(game), gameId = game.id): Release[] {
  return links.flatMap((link) => {
    if (!link.optionId || (link.reason && link.reason !== "verify-required")) return [];
    if (link.externalUrl && !/^https:\/\//i.test(link.externalUrl)) return [];
    const extension = filenameExtension(link.filename);
    const compression = archiveCompression(extension) ?? archiveCompression("." + link.compression.toLowerCase());
    const format = link.format || (compression ? "Game folder" : extension === ".pkg" ? "PKG" :
      extension === ".ffpkg" ? "FFPKG" : "Unknown");
    return [{
      id: link.optionId, pspkgListingId: listingId, gameId, title: game.title, platform,
      pspkgContentKind: link.contentKind ?? "unknown", pspkgGroup: link.group, pspkgLabel: link.label,
      pspkgExternalUrl: link.externalUrl,
      genre: game.genre, tagline: game.tagline, description: game.description, releaseDate: game.releaseDate,
      cover: game.cover, hero: game.hero, artworkLayout: game.artworkLayout, publisher: game.publisher,
      titleId: link.titleId, region: link.region || null, version: link.version || null, edition: link.edition || link.label,
      sourceId: "remote", provider: link.providerHost || link.label, consoleVerified: false,
      filename: link.filename || "", format, compression, hasArchivePassword: link.hasArchivePassword,
      sizeBytes: link.sizeExact ? link.sizeBytes || 0 : 0, sizeEstimateBytes: link.sizeBytes,
      torboxHosts: link.torboxAvailable ? [link.torboxHost || link.providerHost || ""].filter(Boolean) : [],
      torboxCached: link.torboxCached, torboxSizeBytes: link.torboxSizeBytes,
      browserAvailable: true, directAvailable: false,
      notes: [link.label, link.group, link.edition].filter(Boolean).join(" · "),
    }];
  });
}

// Partition after sorting so mirrors keep their normal ranking within each section.
export function downloadSections(sorted: Release[]) {
  const kinds: PspkgContentKind[] = ["game", "addon", "unknown"];
  return kinds.map(kind => ({
    kind, options: sorted.filter(r => (r.pspkgContentKind ?? "game") === kind),
  })).filter(section => section.options.length);
}

function formatRank(format: string) {
  switch (format.toUpperCase()) {
    case "PKG":
    case "FPKG":
    case "FFPKG": return 0;
    case "ZSTD": return 1;
    case "LZ4": return 2;
    case "GAME FOLDER": return 3;
    default: return 4;
  }
}

export function sortDownloadLinks<T extends Release | PspkgChoice>(
  links: readonly T[],
  torboxAvailable: (link: T) => boolean | undefined,
): T[] {
  return links.map((link) => {
    const catalogue = "sourceId" in link;
    const extension = filenameExtension(link.filename);
    const format = extension === ".pkg" || extension === ".ffpkg" ? "PKG" :
      archiveCompression(extension) ? "Game folder" : catalogue ? releaseFormat(link) : link.format;
    return {
      link,
      version: versionKey(catalogue ? releaseVersion(link) : formatVersion(link.version)),
      torbox: torboxRank(torboxAvailable(link), link.torboxCached),
      format: formatRank(format),
    };
  }).sort((a, b) => Number(!a.link.titleId?.trim()) - Number(!b.link.titleId?.trim()) ||
    Number(!a.version) - Number(!b.version) ||
    versionOrder.compare(b.version, a.version) ||
    a.torbox - b.torbox || a.format - b.format).map(({ link }) => link);
}
