import { memo, useEffect, useRef, useState } from "react";
import { Artwork } from "./Artwork";
import type { Game } from "./types";

type Props = {
  games: Game[];
  active: string;
  settle?: boolean;
  detailGame?: Game;
};

export const Backdrop = memo(function Backdrop({
  games,
  active,
  settle = false,
  detailGame,
}: Props) {
  if (settle && !detailGame) return <SettledBackdrop games={games} active={active} />;
  const game = detailGame ?? (active ? games.find((g) => g.id === active) : undefined);
  const thumbnails = detailGame ? [...(detailGame.thumbnailUrls ?? []), detailGame.thumbnail] : [];
  const banners = detailGame
    ? [...thumbnails, game?.heroFallback, game?.artworkLayout === "wide" ? game.hero : undefined]
    : [];
  return (
    <div className="backdrop" aria-hidden="true">
      {game && (
        <GameBackdrop
          key={JSON.stringify([game.id, game.cover, game.coverFallback, banners])}
          game={game}
          banners={banners}
          thumbnails={thumbnails}
        />
      )}
    </div>
  );
});

function SettledBackdrop({ games, active }: Props) {
  const [shown, setShown] = useState(active);
  useEffect(() => {
    // Keep focus/title changes immediate, but don't fetch and decode a new
    // full-screen banner for every repeat while moving along a Discover row.
    const timer = window.setTimeout(() => setShown(active), 300);
    return () => window.clearTimeout(timer);
  }, [active]);
  return (
    <Backdrop
      games={games}
      active={games.some((game) => game.id === shown) ? shown : active}
    />
  );
}

function GameBackdrop({
  game,
  banners,
  thumbnails,
}: {
  game: Game;
  banners: (string | null | undefined)[];
  thumbnails: (string | undefined)[];
}) {
  const [{ wide, attempt }, setImage] = useState({ wide: false, attempt: 0 });
  const bannerImage = useRef<HTMLImageElement>(null);
  const banner = banners.filter(
    (url, index, urls) =>
      !!url &&
      url !== game.cover &&
      url !== game.coverFallback &&
      urls.indexOf(url) === index,
  )[attempt];
  const retry = () => {
    // A late event from the previous image must not skip the next candidate.
    setImage((current) =>
      current.attempt === attempt
        ? { attempt: current.attempt + 1, wide: false }
        : current,
    );
  };
  function imageReady(image: HTMLImageElement) {
    if (
      image.naturalHeight > 0 &&
      image.naturalWidth >= image.naturalHeight * 1.4
    )
      setImage((current) =>
        current.attempt === attempt && !current.wide
          ? { ...current, wide: true }
          : current,
      );
    else retry();
  }
  useEffect(() => {
    const image = bannerImage.current;
    if (!image || !banner) return;
    // Discover -> details remounts this element using an already-cached URL.
    // Do not depend solely on a new load event to reveal decoded artwork.
    const revealCached = () => {
      if (image.complete && image.naturalWidth > 0) imageReady(image);
    };
    revealCached();
    const frame = window.requestAnimationFrame(revealCached);
    return () => window.cancelAnimationFrame(frame);
  }, [banner, attempt]);
  return (
    <>
      {!wide && (
        <div className="backdrop-layer ambient active">
          <Artwork
            game={game}
            src={game.cover}
            fallbackSrc={game.coverFallback}
            alt=""
            priority
            decoding="async"
            referrerPolicy="no-referrer"
          />
        </div>
      )}
      {!!banner && (
        <div className={`backdrop-layer wide${wide ? " active" : ""}`}>
          <Artwork
            kind={thumbnails.includes(banner) ? "thumbnail" : "hero"}
            priority
            key={banner}
            imageRef={bannerImage}
            src={banner}
            alt=""
            decoding="async"
            referrerPolicy="no-referrer"
            onLoad={(event) => imageReady(event.currentTarget)}
            onError={retry}
          />
        </div>
      )}
    </>
  );
}
