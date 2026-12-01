import { t } from "./i18n";
import type { Game } from "./types";

export type PlayStationPlatform = "ps4" | "ps5";
type PlatformReference = { platform?: PlayStationPlatform; titleId?: string };

// Older cached PS5 catalogues predate the explicit platform field.
export function gamePlatform(value: PlatformReference): PlayStationPlatform {
  return value.platform ?? (value.titleId?.startsWith("CUSA") ? "ps4" : "ps5");
}

const platformOrder = ["ps5", "ps4"] as const;

export function gamePlatforms(releases: readonly PlatformReference[]) {
  const platforms = new Set(releases.map(gamePlatform));
  return platformOrder.filter(platform => platforms.has(platform));
}

export function gamePlatformLabels(game: Game): string[] {
  if (game.homebrew) return [gamePlatformLabel(game)];
  const platforms = new Set(gamePlatforms(game.releases));
  // A catalogue anchor can include title IDs for both platforms even when
  // only one platform's release is available to the current view.
  if (!game.addonId) {
    for (const release of game.releases) {
      if (!release.catalogueOnly) continue;
      for (const id of release.titleIds ?? []) {
        if (/^PPSA[0-9]{5}$/.test(id)) platforms.add("ps5");
        if (/^CUSA[0-9]{5}$/.test(id)) platforms.add("ps4");
      }
    }
  }
  const labels = platformOrder.filter(platform => platforms.has(platform)).map(platform => platform.toUpperCase());
  return labels.length ? labels : [gamePlatformLabel(game)];
}

export function gamePlatformLabel(game: PlatformReference & { homebrew?: boolean }) {
  return game.homebrew ? t("Homebrew") : gamePlatform(game).toUpperCase();
}
