import { formatLabel, formatVersion, releaseProvider, releaseVersion, torboxSizeAllowed, type Game, type PspkgChoice, type PspkgContentKind, type Release } from "./types";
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
  // Only the winner is needed here. Keep the first option on tied ranks.
  let best = releases[0];
  let score = rank(best);
  for (let i = 1; i < releases.length; i++) {
    const next = rank(releases[i]);
    if ((next[0] - score[0] || next[1] - score[1] || next[2] - score[2] || next[3] - score[3]) < 0) {
      best = releases[i];
      score = next;
    }
  }
  return best;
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
    if (!link.optionId || link.mirrorOf || (link.reason && link.reason !== "verify-required")) return [];
    // A resolved provider URL is listed with the game's other sources instead.
    if (link.releaseId) return [];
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

// torboxConfigured: with a TorBox key, sources group as TorBox cached ->
// available -> unavailable first; the usual ranking applies inside each group.
export function sortDownloadLinks<T extends Release | PspkgChoice>(
  links: readonly T[],
  torboxAvailable: (link: T) => boolean | undefined,
  torboxConfigured = false,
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
  }).sort((a, b) => (torboxConfigured ? a.torbox - b.torbox : 0) ||
    Number(!a.link.titleId?.trim()) - Number(!b.link.titleId?.trim()) ||
    Number(!a.version) - Number(!b.version) ||
    versionOrder.compare(b.version, a.version) ||
    a.torbox - b.torbox || a.format - b.format).map(({ link }) => link);
}

const PROVIDER_NAMES: Record<string, string> = {
  "vikingfile.com": "VikingFile", "vik1ngfile.site": "VikingFile", "vik1ngf1le.online": "VikingFile",
  "akirabox.com": "AkiraBox", "akirabox.to": "AkiraBox", "datanodes.to": "DataNodes", "datanodes.co": "DataNodes",
  "1fichier.com": "1fichier", "filekeeper.net": "FileKeeper", "datavaults.co": "DataVaults", "rootz.so": "Rootz",
  "buzzheavier.com": "BuzzHeavier", "gofile.io": "Gofile", "sharer.sh": "sharer.sh", "ffdl.cybar.to": "ffdl",
};
export const providerName = (host: string) => PROVIDER_NAMES[host.toLowerCase()] ?? host;

// The hosts a merged source falls back through, or the single provider.
export function sourceProviders(release: Release) {
  const names = [...new Set((release.providers ?? []).map(providerName))];
  return names.length > 1 ? names.join(", ") : names[0] ?? releaseProvider(release);
}

// Version, edition words, DLC, backport and firmware ranges, as the backend
// lists them for merged PSPKG sources. Other sources derive them from their
// file name and edition.
export function sourceKeywords(release: Pick<Release, "keywords" | "filename" | "filenameHint" | "edition">): string[] {
  if (release.keywords) return release.keywords;
  return extractKeywords([release.filename, release.filenameHint, release.edition ?? undefined]);
}

export function extractKeywords(texts: readonly (string | undefined)[]): string[] {
  const parts = texts.filter((text): text is string => !!text);
  const found: string[] = [];
  const add = (value: string) => {
    if (!found.some((known) => known.toLowerCase() === value.toLowerCase())) found.push(value);
  };
  for (const text of parts) {
    for (const match of text.matchAll(/(?<![A-Za-z0-9.])[vV]?(\d{1,2}(?:\.\d{2,3})+)(?![A-Za-z0-9]|\.\d)/g)) add("v" + match[1]);
  }
  const words = new Set(parts.flatMap((text) => text.toLowerCase().split(/[^a-z0-9]+/)));
  for (const [names, label] of [[["ultimate"], "Ultimate"], [["deluxe"], "Deluxe"], [["special"], "Special"],
    [["edition"], "Edition"], [["dlc", "dlcs"], "DLC"], [["backport", "backported"], "Backport"]] as const) {
    if (names.some((name) => words.has(name))) add(label);
  }
  const ranges: string[] = [];
  for (const text of parts) {
    for (const match of text.matchAll(/(?<!\d)(\d{1,2})\.xx(?:\s*(?:-|~|to\s)\s*(\d{1,2})\.xx|(\+))?/gi)) {
      const range = match[2] ? `${match[1]}.xx-${match[2]}.xx` : `${match[1]}.xx${match[3] ?? ""}`;
      if (!ranges.includes(range)) ranges.push(range);
    }
  }
  for (const range of ranges) {
    if (!/[-+]/.test(range) && ranges.some((other) => other !== range && other.startsWith(range))) continue;
    add(range);
  }
  return found;
}
