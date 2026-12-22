import { api, ApiError } from "../api";
import type { Release, System } from "../types";
import { groupGames } from "./categorize";

export type CatalogueIdentity = Pick<System, "version" | "instanceId" | "catalogueRevision" | "firmware">;

export function catalogueKey(system: CatalogueIdentity) {
  return JSON.stringify([system.version, system.instanceId, system.catalogueRevision, system.firmware]);
}

export type Views = Pick<System, "gamesRevision" | "addonsRevision"> & {
  key: string;
  target: string;
};

export function catalogueViews(system: System): Views {
  const key = catalogueKey(system);
  const { gamesRevision, addonsRevision } = system;
  // A partial capability is not proof that either list is unchanged.
  if (typeof gamesRevision === "string" && gamesRevision && typeof addonsRevision === "string" && addonsRevision) {
    return { key, target: JSON.stringify([key, gamesRevision, addonsRevision]), gamesRevision, addonsRevision };
  }
  return { key, target: JSON.stringify([key, system.remoteGeneration]) };
}

export async function loadViews(next: Views, loaded: Views, signal: AbortSignal) {
  const reuse = loaded.key === next.key;
  const options = { timeoutMs: 60000, signal };
  const [games, addons] = await Promise.all([
    reuse && next.gamesRevision && next.gamesRevision === loaded.gamesRevision
      ? undefined
      : api<Release[]>("/catalog", undefined, { ...options, viewRevision: next.gamesRevision }),
    reuse && next.addonsRevision && next.addonsRevision === loaded.addonsRevision
      ? undefined
      : api<Release[]>("/addons", undefined, { ...options, viewRevision: next.addonsRevision }).catch(error => {
        // Only older services can legitimately lack this endpoint.
        if (!next.addonsRevision && error instanceof ApiError && error.status === 404) return [];
        throw error;
      }),
  ]);
  if (signal.aborted) return {};
  // Validate both responses and finish grouping before publishing either.
  return { games: games && groupGames(games), addons: addons && groupGames(addons) };
}
