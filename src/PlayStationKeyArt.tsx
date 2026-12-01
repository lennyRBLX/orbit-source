import { useEffect, useRef } from "react";
import type { Game } from "./types";

export function hasPlayStationKeyArt(game: Game) {
  return (
    !game.addonId && (game.id === "grand-theft-auto-vi" || game.id === "grand-theft-auto-vi-gta-6")
  );
}

export function PlayStationKeyArt({ alt, onLoad, onError }: {
  alt: string;
  onLoad?: (image: HTMLImageElement) => void;
  onError: () => void;
}) {
  const ref = useRef<HTMLImageElement>(null);
  const reportedSource = useRef<string | undefined>(undefined);
  function reportReady(image: HTMLImageElement) {
    const source = image.currentSrc || image.src;
    if (!image.naturalWidth || reportedSource.current === source) return;
    reportedSource.current = source;
    onLoad?.(image);
  }
  useEffect(() => {
    if (ref.current?.complete) reportReady(ref.current);
  }, [onLoad]);

  return (
    <picture>
      <source media="(max-width: 767px)" srcSet="/game-art/grand-theft-auto-vi-mobile.jpg" />
      <img
        ref={ref}
        src="/game-art/grand-theft-auto-vi-desktop.jpg"
        alt={alt}
        decoding="async"
        loading="eager"
        fetchPriority="high"
        onLoad={event => reportReady(event.currentTarget)}
        onError={onError}
      />
    </picture>
  );
}
