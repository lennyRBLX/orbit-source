import { createContext, useContext, useEffect, useRef, useState, type ImgHTMLAttributes } from "react";
import { acquireArtwork, cachedArtwork, rejectArtwork, type ArtworkLease } from "./artworkCache";
import { watchArtwork } from "./artworkVisibility";
import { artworkRequest, gameArtwork, isGameArtwork, isLibraryIcon, type ArtKind, type ArtworkInput, type ArtworkRequest } from "./artworkRoute";
import type { Game, Job, LibraryGame } from "./types";

export const LibraryIcons = createContext<ReadonlyMap<string, string>>(new Map());
export const ArtworkScope = createContext("");
export const BoundTileArtwork = createContext(false);
type DownloadArtwork = Pick<Job, "titleId" | "gameId">;
export type ArtworkGame = (Pick<Game, "releases" | "deferCover"> | Pick<LibraryGame, "titleId"> | DownloadArtwork) &
  Pick<LibraryGame, "cover" | "coverFallback">;

export function downloadArtwork(job: Job, game?: Game): ArtworkGame {
  return {
    titleId: job.titleId,
    gameId: game?.baseGameId || game?.id || job.baseGameId || job.gameId,
    cover: game?.cover,
    coverFallback: game?.coverFallback,
  };
}

type Props = Omit<
  ImgHTMLAttributes<HTMLImageElement>,
  "src" | "loading" | "fetchPriority"
> & {
  src?: string;
  sources?: ArtworkInput[];
  game?: ArtworkGame;
  fallbackSrc?: string | null;
  priority?: boolean;
  retainOffscreen?: boolean;
  kind?: ArtKind;
  preferCatalogueCover?: boolean;
  preferFirstSource?: boolean;
  placeholder?: string | null;
  onArtworkLoad?: (image: HTMLImageElement) => boolean | void;
  onArtworkUnavailable?: () => void;
};
type Source = ArtworkInput & { src: string };

export function Artwork({
  game, src, fallbackSrc, sources = [], kind = "cover", preferCatalogueCover = false,
  preferFirstSource = false, placeholder = "/orbit.svg", className, ...props
}: Props) {
  const icons = useContext(LibraryIcons);
  const scope = useContext(ArtworkScope);
  const titleId = game && ("titleId" in game ? game.titleId : game.releases.find(r => icons.has(r.titleId))?.titleId);
  const icon = titleId ? icons.get(titleId) : undefined;
  const anchor = game && "releases" in game && !game.deferCover
    ? game.releases.find(r => r.catalogueOnly) : undefined;
  const archiveId = game && "gameId" in game ? game.gameId : anchor?.baseGameId || anchor?.gameId;
  const catalogueCover = archiveId ? gameArtwork(archiveId, "cover") : undefined;
  const firstCover = preferCatalogueCover ? catalogueCover : undefined;
  const inputs = [
    { src: firstCover, kind: "cover" as const },
    ...sources,
    ...[src, fallbackSrc, game?.cover, game?.coverFallback, catalogueCover]
      .map(src => ({ src, kind })),
    { src: icon, kind: "cover" as const },
  ];
  const seen = new Set<string>();
  const candidates = inputs.filter((input): input is Source => {
    if (!input.src || input.src === "/orbit.svg" || seen.has(input.src)) return false;
    if (preferCatalogueCover && isGameArtwork(input.src, "text-logo")) return false;
    seen.add(input.src);
    return true;
  });
  // An installed icon is the last choice when catalogue artwork is available.
  const ordered = [
    ...candidates.filter(({ src }) => !isLibraryIcon(src)),
    ...candidates.filter(({ src }) => isLibraryIcon(src)),
  ];
  // Explicit banner sources are validated individually for their placement.
  const bundleFallbacks = sources.length === 0;
  return <ArtworkImage
    key={JSON.stringify([scope, ordered, placeholder, bundleFallbacks, firstCover, preferFirstSource])}
    {...props}
    className={preferCatalogueCover ? ["catalogue-card-art", className].filter(Boolean).join(" ") : className}
    sources={ordered}
    placeholder={placeholder}
    bundleFallbacks={bundleFallbacks}
    keepFirst={preferFirstSource || !!firstCover}
  />;
}

export function TileArtwork({ game, priority }: { game: Game; priority?: boolean }) {
  return (
    <Artwork
      game={game}
      preferCatalogueCover
      alt=""
      width="600"
      height="600"
      priority={priority}
      retainOffscreen
      decoding="async"
      referrerPolicy="no-referrer"
    />
  );
}

function prepareSources(sources: Source[], bundleFallbacks: boolean) {
  return sources.map(({ src, kind }, index) => {
    const next = sources[index + 1];
    // The catalogue proxy can try two provider images with the same sizing.
    const pair = bundleFallbacks && kind !== "text-logo" && src.startsWith("https://")
      && next?.kind === kind && next.src.startsWith("https://");
    return { src, request: artworkRequest(src, kind, pair ? next.src : undefined), failureStep: pair ? 2 : 1 };
  });
}

function ArtworkImage({
  sources, placeholder, bundleFallbacks, keepFirst, priority = false, retainOffscreen = false,
  onArtworkLoad, onArtworkUnavailable, onLoad, onError, ...props
}: Omit<Props, "src" | "fallbackSrc" | "game" | "kind" | "sources" | "preferCatalogueCover"> & {
  sources: Source[];
  placeholder: string | null;
  bundleFallbacks: boolean;
  keepFirst: boolean;
}) {
  const scope = useContext(ArtworkScope);
  const ref = useRef<HTMLImageElement>(null);
  const boundRetention = useContext(BoundTileArtwork) && retainOffscreen;
  const [candidates] = useState(() => prepareSources(sources, bundleFallbacks));
  const [attempt, setAttempt] = useState(() => {
    if (keepFirst || candidates[0]?.request?.policy === "text-logo") return 0;
    const cached = candidates.findIndex(({ request }) => request && cachedArtwork(request, scope));
    return Math.max(0, cached);
  });
  const [visible, setVisible] = useState<boolean | undefined>(() => {
    const request = candidates[attempt]?.request;
    return retainOffscreen && (priority || (request && cachedArtwork(request, scope))) ? true : undefined;
  });
  const [ready, setReady] = useState<{ request: ArtworkRequest; lease: ArtworkLease }>();
  const initiallyVisible = useRef(visible === true);
  const candidate = candidates[attempt];
  const request = candidate?.request;
  const load = priority || visible === true;
  const activeLease = ready?.request === request ? ready?.lease : undefined;
  const url = request
    ? (load || visible === undefined ? activeLease?.imageUrl() ?? cachedArtwork(request, scope) : undefined)
    : (load ? candidate?.src ?? placeholder ?? undefined : undefined);
  const advance = (step = 1) => setAttempt(current => current === attempt ? current + step : current);

  useEffect(() => {
    if (!candidate) onArtworkUnavailable?.();
  }, [candidate, onArtworkUnavailable]);

  useEffect(() => {
    if (retainOffscreen && priority) setVisible(true);
    if (priority || !ref.current || (retainOffscreen && !boundRetention && visible)) return;
    return watchArtwork(ref.current, setVisible, {
      retainOffscreen, boundRetention, initiallyVisible: initiallyVisible.current,
    });
  }, [priority, retainOffscreen, boundRetention, retainOffscreen && !boundRetention && visible === true]);

  useEffect(() => {
    if (!load || !request) {
      setReady(undefined);
      return;
    }
    let alive = true;
    const lease = acquireArtwork(request, scope);
    void lease.ready.then(
      () => { if (alive) setReady({ request, lease }); },
      () => { if (alive) advance(candidate.failureStep); },
    );
    return () => { alive = false; lease.release(); };
  }, [load, request, attempt, scope]);

  const reported = useRef<string | undefined>(undefined);
  function reportReady(image: HTMLImageElement) {
    if (!url || reported.current === url || image.getAttribute("src") !== url) return;
    reported.current = url;
    // A valid image can be unsuitable for this placement without invalidating it for other consumers.
    if (candidate && onArtworkLoad?.(image) === false) advance();
  }
  useEffect(() => {
    const image = ref.current;
    if (image?.complete && image.naturalWidth > 0) reportReady(image);
  }, [url]);

  if (priority && placeholder === null && !url) return null;
  return (
    <img
      {...props}
      ref={ref}
      src={url}
      data-text-logo={request?.policy === "text-logo" ? "" : undefined}
      loading="eager"
      fetchPriority={priority ? "high" : "auto"}
      onLoad={event => {
        reportReady(event.currentTarget);
        onLoad?.(event);
      }}
      onError={event => {
        // An idle blob can be evicted between render and acquiring a lease.
        // A missing cache entry in that window says nothing about decoding.
        if (request && url && !(activeLease?.reject(url) || rejectArtwork(request, url, scope))) return;
        reported.current = undefined;
        onError?.(event);
        if (candidate) advance();
      }}
    />
  );
}
