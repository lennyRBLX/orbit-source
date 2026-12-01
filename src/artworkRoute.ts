export type ArtKind = "cover" | "hero" | "thumbnail" | "text-logo";
type CatalogueArtKind = ArtKind | "key-art" | "detail-thumbnail";
export type ArtworkInput = { src?: string | null; kind: ArtKind };
export type ArtworkRequest = { path: string; policy: "image" | "cover" | "text-logo" | "preview" };

function validGameId(id: string) {
  return /^[a-zA-Z0-9_.-]{1,63}$/.test(id) && id !== "." && id !== "..";
}

export function gameArtwork(id: string, kind: CatalogueArtKind) {
  return validGameId(id) ? `/api/v1/art/${id}/${kind}` : undefined;
}

function gameArtworkKind(src?: string | null) {
  const match = src?.match(/^\/api\/v1\/art\/([^/]+)\/(cover|hero|thumbnail|text-logo|background|key-art|detail-thumbnail|preview-(?:full-)?(?:[0-5]?[0-9]|6[0-3]))$/);
  return match && validGameId(match[1]) ? match[2] : undefined;
}

export function fullGamePreview(src: string) {
  return isGameArtwork(src) ? src.replace(/\/preview-(\d+)$/, "/preview-full-$1") : src;
}

export function isGameArtwork(src?: string | null, kind?: CatalogueArtKind) {
  const actual = gameArtworkKind(src);
  return !!actual && (!kind || actual === kind);
}

export function isLibraryIcon(src: string) {
  return /^\/api\/v1\/art\/[A-Z]{4}[0-9]{5}\/icon\?v=[0-9a-f]{16}$/.test(src);
}

export function artworkRequest(src: string, kind: ArtKind, fallback?: string): ArtworkRequest | undefined {
  const role = gameArtworkKind(src);
  if (role) {
    return {
      path: `${src}?catalogueOnly=1`,
      policy: role === "text-logo" || role === "cover" ? role : role.startsWith("preview-") ? "preview" : "image",
    };
  }
  if (isLibraryIcon(src)) return { path: src, policy: "image" };
  if (!src.startsWith("https://") || kind === "text-logo") return;
  const query = new URLSearchParams({ src, kind });
  if (fallback?.startsWith("https://") && fallback !== src) query.set("fallback", fallback);
  return { path: `/api/v1/artwork?${query}`, policy: kind === "cover" ? "cover" : "image" };
}
