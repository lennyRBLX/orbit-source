import { createContext, useContext, useEffect, useRef, useState, type ImgHTMLAttributes } from "react";
import { acquireArtwork, type ArtKind } from "./artworkCache";
import { watchArtwork } from "./artworkVisibility";
import { isGameArtwork, isLibraryIcon } from "./artworkRoute";
import type { Game, LibraryGame } from "./types";

export const LibraryIcons = createContext<ReadonlyMap<string, string>>(new Map());
export type ArtworkGame = (Pick<Game, "releases" | "deferCover"> | Pick<LibraryGame, "titleId">) &
  Pick<LibraryGame, "cover" | "coverFallback">;

type Props = Omit<
  ImgHTMLAttributes<HTMLImageElement>,
  "src" | "loading" | "fetchPriority"
> & {
  src?: string;
  game?: ArtworkGame;
  fallbackSrc?: string | null;
  priority?: boolean;
  kind?: ArtKind;
  imageRef?: { current: HTMLImageElement | null };
};
export function Artwork({ game, src, fallbackSrc, ...props }: Props) {
  const icons = useContext(LibraryIcons);
  const titleId = game && ("titleId" in game ? game.titleId : game.releases.find(r => icons.has(r.titleId))?.titleId);
  const icon = titleId ? icons.get(titleId) : undefined;
  const anchor = game && "releases" in game && !game.deferCover
    ? game.releases.find(r => r.catalogueOnly) : undefined;
  const archiveId = anchor?.baseGameId || anchor?.gameId;
  const catalogueCover = archiveId ? `/api/v1/art/${archiveId}/cover` : undefined;
  const candidates = [...new Set([src, fallbackSrc, game?.cover, game?.coverFallback, catalogueCover].filter(
    (url): url is string => !!url && url !== "/orbit.svg" && !isLibraryIcon(url),
  ))];
  if (icon) candidates.push(icon);
  return <ArtworkImage key={JSON.stringify([props.kind, ...candidates])} {...props} candidates={candidates} />;
}
function ArtworkImage({ candidates, priority = false, kind = "cover", imageRef, onError, ...props }:
  Omit<Props, "src" | "fallbackSrc" | "game"> & { candidates: string[] }) {
  const ref = useRef<HTMLImageElement>(null);
  const [visible, setVisible] = useState(false);
  const [attempt, setAttempt] = useState(0);
  const [resolved, setResolved] = useState<string>();
  const load = priority || visible;
  const source = candidates[attempt] || "/orbit.svg";
  // The catalogue proxy can try two remote images in one request.
  const next = candidates[attempt + 1];
  const bundledFallback = source.startsWith("https://") && next?.startsWith("https://") ? next : undefined;
  useEffect(() => {
    if (!priority && ref.current)
      return watchArtwork(ref.current, setVisible);
  }, [priority]);
  useEffect(() => {
    if (!load) {
      setResolved(undefined);
      return;
    }
    if (!source.startsWith("https://") && !isGameArtwork(source) && !isLibraryIcon(source)) { setResolved(source); return; }
    let alive = true;
    setResolved(undefined);
    const request = acquireArtwork(source, bundledFallback, kind);
    request.ready.then(url => { if (alive) setResolved(url); }, () => {
      if (!alive) return;
      setAttempt(attempt + (bundledFallback ? 2 : 1));
    });
    return () => { alive = false; request.release(); };
  }, [load, source, bundledFallback, kind, attempt]);
  return (
    <img
      {...props}
      ref={node => { ref.current = node; if (imageRef) imageRef.current = node; }}
      src={load ? resolved : undefined}
      loading="eager"
      fetchPriority={priority ? "high" : "auto"}
      onError={event => {
        if (onError) onError(event);
        else if (source !== "/orbit.svg") setAttempt(attempt + 1);
      }}
    />
  );
}
