import { type ReactNode, useState } from "react";
import { Artwork } from "./Artwork";
import { isGameArtwork } from "./artworkRoute";

export function GameTitle({ logo, children }: {
  logo?: string;
  children: ReactNode;
}) {
  if (!logo || !isGameArtwork(logo, "text-logo")) return children;
  return <TitleArtwork key={logo} source={logo}>{children}</TitleArtwork>;
}

function TitleArtwork({ source, children }: {
  source: string;
  children: ReactNode;
}) {
  const [loaded, setLoaded] = useState(false);
  return (
    <>
      <span className={loaded ? "sr-title" : undefined}>{children}</span>
      <Artwork
        className="game-title-logo"
        src={source}
        kind="text-logo"
        placeholder={null}
        priority
        alt=""
        hidden={!loaded}
        decoding="async"
        onArtworkLoad={() => setLoaded(true)}
        onError={() => setLoaded(false)}
      />
    </>
  );
}
