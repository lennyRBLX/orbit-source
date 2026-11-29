export function isGameArtwork(src?: string | null) {
  return !!src && /^\/api\/v1\/art\/[a-zA-Z0-9_.-]{1,63}\/(cover|thumbnail)$/.test(src);
}

export function isLibraryIcon(src: string) {
  return /^\/api\/v1\/art\/[A-Z]{4}[0-9]{5}\/icon\?v=[0-9a-f]{16}$/.test(src);
}
