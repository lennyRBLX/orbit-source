import { useState, type CSSProperties, type ReactNode } from "react";
import { createPortal } from "react-dom";
import { Artwork } from "./Artwork";
import { fullGamePreview, isGameArtwork } from "./artworkRoute";
import { Icon, Modal } from "./components";
import { MetacriticLogo, MetacriticScore } from "./GameInsights";
import { hasPlayStationKeyArt, PlayStationKeyArt } from "./PlayStationKeyArt";
import { formatDate, formatNumber, t, tn } from "./i18n";
import type { Game } from "./types";
import { gamePlatformLabels } from "./platform";
import type { GameInsights } from "./insights";

function fullReleaseDate(date: string) {
  return /^\d{4}-\d{2}-\d{2}$/.test(date) && Number.isFinite(Date.parse(date))
    ? formatDate(new Date(date), { dateStyle: "long", timeZone: "UTC" })
    : date;
}

export function GameRatings({
  game,
  metacritic,
}: {
  game: Game;
  metacritic?: GameInsights["metacritic"];
}) {
  const rating = game.playStationRating;
  const count = game.playStationRatingCount;
  const hasStars = rating != null && count != null && count > 0;
  if (!metacritic && !hasStars) return null;
  const score = hasStars ? formatNumber(rating, { maximumFractionDigits: 2 }) : "";
  return (
    <div className="game-ratings" role="group" aria-label={t("Ratings")}>
      {metacritic && (
        <span
          className="game-rating"
          role="group"
          aria-label={t("Metacritic: {score} out of 100", { score: metacritic.score })}
        >
          <MetacriticLogo url={metacritic.url} />
          <MetacriticScore score={metacritic.score} />
        </span>
      )}
      {metacritic && hasStars && <span className="game-rating-divider" aria-hidden="true" />}
      {hasStars && (
        <span
          className="game-rating"
          role="group"
          aria-label={t("PlayStation Store: {score} out of 5 stars, {ratings}", {
            score,
            ratings: tn(count, "{count} rating", "{count} ratings"),
          })}
        >
          <span className="game-rating-stars" aria-hidden="true">
            ☆☆☆☆☆
            <span style={{ width: `${(rating / 5) * 100}%` }}>★★★★★</span>
          </span>
          <strong>{score}</strong>
          <span className="game-rating-count">
            {tn(count, "{count} rating", "{count} ratings")}
          </span>
        </span>
      )}
    </div>
  );
}

const maturityBadges = new Map([
  ["esrb everyone", "everyone"],
  ["esrb everyone 10+", "everyone-10"],
  ["esrb teen", "teen"],
  ["esrb mature", "mature"],
  ["esrb mature 17+", "mature"],
  ["esrb adults only", "adults-only"],
  ["esrb adults only 18+", "adults-only"],
  ["esrb rating pending", "rating-pending"],
  ["esrb rating pending likely mature 17+", "rating-pending-likely-mature"],
]);

export function GameDetailFacts({ game, publisher = false }: {
  game: Game;
  publisher?: boolean;
}) {
  const platforms = gamePlatformLabels(game);
  const maturityBadge = maturityBadges.get(game.maturityLabel?.trim().toLowerCase() ?? "");
  return (
    <dl className="facts game-facts game-detail-facts">
      {game.releaseDate && (
        <div>
          <dt>{t("Release date")}</dt>
          <dd>
            <time dateTime={game.releaseDate}>{fullReleaseDate(game.releaseDate)}</time>
          </dd>
        </div>
      )}
      {game.developerName && (
        <div>
          <dt>{t("Developer")}</dt>
          <dd>
            <bdi>{game.developerName}</bdi>
          </dd>
        </div>
      )}
      {game.maturityLabel && (
        <div>
          <dt>{t("Maturity rating")}</dt>
          <dd>
            {maturityBadge ? (
              <img
                className="maturity-badge"
                src={`/ratings/esrb-${maturityBadge}.svg`}
                alt={game.maturityLabel}
              />
            ) : (
              <bdi>{game.maturityLabel}</bdi>
            )}
          </dd>
        </div>
      )}
      <div>
        <dt>{platforms.length > 1 ? t("Platforms") : t("Platform")}</dt>
        <dd><bdi>{platforms.join(", ")}</bdi></dd>
      </div>
      {publisher && game.publisher && (
        <div>
          <dt>{t("Publisher")}</dt>
          <dd>
            <bdi>{game.publisher}</bdi>
          </dd>
        </div>
      )}
    </dl>
  );
}

export function GameDetailThumbnail({
  game,
  fallback = null,
}: {
  game: Game;
  fallback?: ReactNode;
}) {
  return <DetailThumbnail
    key={JSON.stringify([game.id, game.addonId, game.thumbnailUrl, game.keyArt])}
    game={game}
    fallback={fallback}
  />;
}

function DetailThumbnail({ game, fallback }: {
  game: Game;
  fallback: ReactNode;
}) {
  const [unavailable, setUnavailable] = useState(false);
  const [bundledKeyArtFailed, setBundledKeyArtFailed] = useState(false);
  const sizedThumbnail = isGameArtwork(game.thumbnailUrl, "detail-thumbnail");
  const keyArt = sizedThumbnail ? game.thumbnailUrl : game.keyArt || game.thumbnailUrl;
  const bundledKeyArt = hasPlayStationKeyArt(game) && !bundledKeyArtFailed;
  if (!bundledKeyArt && (!keyArt || unavailable)) return fallback;
  const theme =
    game.themeColor && /^#[0-9a-f]{6}$/i.test(game.themeColor) ? game.themeColor : undefined;
  return (
    <div
      className="game-detail-thumbnail"
      style={theme ? ({ "--game-theme": theme } as CSSProperties) : undefined}
    >
      {bundledKeyArt ? (
        <PlayStationKeyArt alt={game.title} onError={() => setBundledKeyArtFailed(true)} />
      ) : (
        <Artwork
          kind="thumbnail"
          src={keyArt}
          fallbackSrc={sizedThumbnail ? game.keyArt : game.thumbnailUrl}
          preferFirstSource
          alt=""
          priority
          decoding="async"
          placeholder={null}
          onArtworkUnavailable={() => setUnavailable(true)}
        />
      )}
    </div>
  );
}

export function GamePreviews({ game }: { game: Game }) {
  const [selection, setSelection] = useState<number | null>(null);
  const previews = game.previewUrls;
  if (!previews?.length) return null;

  const expanded = selection === null ? undefined : previews[selection];
  const hasNavigation = previews.length > 1;
  const previewLabel = (index: number) => t("Preview {number}", { number: index + 1 });

  return (
    <section className="game-previews" aria-label={t("Previews")}>
      <h2>{t("Previews")}</h2>
      <ul className="game-preview-list" data-scroll="x">
        {previews.map((url, index) => (
          <li key={url}>
            <button
              type="button"
              aria-haspopup="dialog"
              aria-label={previewLabel(index)}
              onClick={(event) => {
                event.currentTarget.focus({ preventScroll: true });
                setSelection(index);
              }}
            >
              <Artwork kind="thumbnail" src={url} alt="" decoding="async" placeholder={null} />
            </button>
          </li>
        ))}
      </ul>
      {selection !== null && expanded && createPortal(
        <Modal
          title={t("Previews")}
          close={() => setSelection(null)}
          className={hasNavigation ? "game-preview-gallery has-navigation" : "game-preview-gallery"}
          scrimClassName="game-preview-scrim"
        >
          <ExpandedGamePreview key={expanded} src={expanded} label={previewLabel(selection)} />
          {hasNavigation && (
            <div className="game-preview-controls">
              <button
                className="icon-button"
                type="button"
                aria-label={t("Previous")}
                onClick={() => setSelection((selection + previews.length - 1) % previews.length)}
              >
                <Icon name="back" />
              </button>
              <button
                className="icon-button"
                type="button"
                aria-label={t("Next")}
                onClick={() => setSelection((selection + 1) % previews.length)}
              >
                <Icon name="chevron" />
              </button>
            </div>
          )}
        </Modal>,
        document.body,
      )}
    </section>
  );
}

function ExpandedGamePreview({ src, label }: { src: string; label: string }) {
  const fullSrc = fullGamePreview(src);
  const [thumbnailRatio, setThumbnailRatio] = useState<number>();
  const [fullRatio, setFullRatio] = useState<number>();

  return (
    <>
      {fullSrc !== src && fullRatio === undefined && (
        <Artwork
          className="game-preview-placeholder"
          kind="thumbnail"
          src={src}
          alt={label}
          priority
          decoding="async"
          placeholder={null}
          style={thumbnailRatio
            ? { "--preview-ratio": thumbnailRatio } as CSSProperties
            : { visibility: "hidden" }}
          onArtworkLoad={({ naturalWidth, naturalHeight }) => {
            if (naturalHeight) setThumbnailRatio(naturalWidth / naturalHeight);
          }}
        />
      )}
      <Artwork
        className="game-preview-expanded"
        kind="thumbnail"
        src={fullSrc}
        alt={label}
        priority
        decoding="async"
        placeholder={null}
        style={fullRatio
          ? { "--preview-ratio": fullRatio } as CSSProperties
          : { visibility: "hidden" }}
        onArtworkLoad={({ naturalWidth, naturalHeight }) => {
          if (naturalHeight) setFullRatio(naturalWidth / naturalHeight);
        }}
      />
    </>
  );
}
