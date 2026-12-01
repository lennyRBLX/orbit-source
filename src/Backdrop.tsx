import { memo, useEffect, useState, type CSSProperties } from "react";
import { Artwork } from "./Artwork";
import { hasPlayStationKeyArt, PlayStationKeyArt } from "./PlayStationKeyArt";
import { gameArtwork, isGameArtwork, type ArtworkInput } from "./artworkRoute";
import { catalogueAnchor } from "./catalog/qualify";
import type { Game } from "./types";

type Props = {
  games: Game[];
  active: string;
  settle?: boolean;
  preview?: boolean;
  discoverHero?: boolean;
  detailGame?: Game;
};

export const Backdrop = memo(function Backdrop({
  games,
  active,
  settle = false,
  preview = false,
  discoverHero = false,
  detailGame,
}: Props) {
  const [shown, setShown] = useState(active);
  useEffect(() => {
    if (!settle || !active || detailGame) {
      setShown(detailGame?.id || active);
      return;
    }
    // Don't fetch and decode a new banner for every step along a Discover row.
    const timer = window.setTimeout(() => setShown(active), 300);
    return () => window.clearTimeout(timer);
  }, [active, settle, detailGame?.id]);
  const game = detailGame ?? (active && settle ? games.find((g) => g.id === shown) : undefined)
    ?? (active ? games.find((g) => g.id === active) : undefined);
  const showBanners = preview || !!detailGame;
  const bundledKeyArt = !!game && showBanners && hasPlayStationKeyArt(game);
  const anchor = game && showBanners ? catalogueAnchor(game) : undefined;
  const archiveId = anchor?.baseGameId || anchor?.gameId;
  const archiveThumbnail = archiveId && gameArtwork(archiveId, "thumbnail");
  const keyArt = game?.keyArt || (archiveId && !game?.addonId ? gameArtwork(archiveId, "key-art") : undefined);
  const banners: ArtworkInput[] = game && showBanners
    ? [
      ...[
        keyArt,
        // The catalogue's detail thumbnail is another rendition of the key art.
        isGameArtwork(game.thumbnailUrl, "detail-thumbnail") ? game.thumbnailUrl : undefined,
        game.backgroundUrl,
        game.thumbnailUrl,
        game.thumbnail,
        archiveThumbnail,
      ]
        .map(src => ({ src, kind: "thumbnail" as const })),
      { src: game.artworkLayout === "wide" ? game.hero : undefined, kind: "hero" as const },
      { src: game.heroFallback, kind: "hero" as const },
    ].filter(({ src }) => src && src !== game.cover && src !== game.coverFallback)
    : [];
  const theme = detailGame ? detailGame.themeColor : discoverHero ? game?.themeColor : undefined;
  const style = theme && /^#[0-9a-f]{6}$/i.test(theme) ? themeFadeStyle(theme) : undefined;
  return (
    <div className={`backdrop${style ? " game-themed" : ""}`} style={style} aria-hidden="true">
      {game && (
        <GameBackdrop
          key={JSON.stringify(bundledKeyArt
            ? [game.id, discoverHero]
            : [game.id, discoverHero, game.cover, game.coverFallback, banners])}
          game={game}
          banners={banners}
          bundledKeyArt={bundledKeyArt}
          preferKeyArt={!!keyArt && banners[0]?.src === keyArt}
          discoverHero={discoverHero}
        />
      )}
    </div>
  );
});

function themeFadeStyle(theme: string): CSSProperties {
  const rgb = [1, 3, 5].map((start) => Number.parseInt(theme.slice(start, start + 2), 16));
  // Keep white text readable even when the artwork's dominant color is bright.
  const scale = Math.min(1, 105 / Math.max(...rgb));
  return {
    "--game-fade-rgb": rgb.map((channel) => Math.round(channel * scale)).join(", "),
  } as CSSProperties;
}

function GameBackdrop({
  game,
  banners,
  bundledKeyArt,
  preferKeyArt,
  discoverHero,
}: {
  game: Game;
  banners: ArtworkInput[];
  bundledKeyArt: boolean;
  preferKeyArt: boolean;
  discoverHero: boolean;
}) {
  const [wide, setWide] = useState(false);
  const [blurSource, setBlurSource] = useState<string>();
  const [bundledKeyArtFailed, setBundledKeyArtFailed] = useState(false);
  const showBundledKeyArt = bundledKeyArt && !bundledKeyArtFailed;
  function showWide(image: HTMLImageElement) {
    if (discoverHero) setBlurSource(image.currentSrc || image.src);
    setWide(true);
  }
  return (
    <>
      <div className={`backdrop-layer ambient${wide ? "" : " active"}`}>
        <Artwork
          game={game}
          preferCatalogueCover
          src={game.cover}
          fallbackSrc={game.coverFallback}
          alt=""
          priority
          decoding="async"
          referrerPolicy="no-referrer"
        />
      </div>
      {(showBundledKeyArt || banners.length > 0) && (
        <div className={`backdrop-layer wide${wide ? " active" : ""}`}>
          {showBundledKeyArt ? (
            <PlayStationKeyArt alt="" onLoad={showWide} onError={() => {
              setWide(false);
              setBundledKeyArtFailed(true);
            }} />
          ) : (
            <Artwork
              sources={banners}
              preferFirstSource={preferKeyArt}
              placeholder={null}
              priority
              alt=""
              decoding="async"
              referrerPolicy="no-referrer"
              onArtworkLoad={(image) => {
                if (!image.naturalHeight || image.naturalWidth < image.naturalHeight * 1.4)
                  return false;
                showWide(image);
              }}
              onError={() => setWide(false)}
            />
          )}
          {wide && discoverHero && blurSource && (
            <img className="discover-art-blur" src={blurSource} alt="" decoding="async" referrerPolicy="no-referrer" />
          )}
        </div>
      )}
    </>
  );
}
