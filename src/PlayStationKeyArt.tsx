import type { Game } from "./types";

export function hasPlayStationKeyArt(game: Game) {
  return (
    !game.addonId && (game.id === "grand-theft-auto-vi" || game.id === "grand-theft-auto-vi-gta-6")
  );
}

export function PlayStationKeyArt({ alt, onLoad }: { alt: string; onLoad?: () => void }) {
  return (
    <picture>
      <source media="(max-width: 767px)" srcSet="/game-art/grand-theft-auto-vi-mobile.jpg" />
      <img
        src="/game-art/grand-theft-auto-vi-desktop.jpg"
        alt={alt}
        decoding="async"
        loading="eager"
        fetchPriority="high"
        onLoad={onLoad}
      />
    </picture>
  );
}
