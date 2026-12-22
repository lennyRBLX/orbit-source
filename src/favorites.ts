import { api, apiSessionRevision } from "./api";
import { t } from "./i18n";

export type FavoriteReply = {
  favorites?: string[];
  favoritesRevision?: string;
  favoritesUnchanged?: boolean;
};

type Publish = (ids: string[]) => void;
type FavoriteList = { favorites: string[]; favoritesRevision?: string };

export async function requestFavorites(body?: { gameId: string; favorite: boolean } | { gameIds: string[]; favorite: false }): Promise<FavoriteList> {
  const reply = await api<string[] | FavoriteList>("/favorites?snapshot=1", body);
  if (Array.isArray(reply)) return { favorites: reply };
  if (!Array.isArray(reply?.favorites)) throw new Error(t("Orbit could not complete this request."));
  return reply;
}

// Only send a revision we have applied in this pairing session.
export class FavoriteCache {
  private revision = "";
  private generation = 0;
  private epoch = 0;
  private grouped = false;
  private writing: Promise<boolean> | null = null;
  private instance?: string;
  private session = apiSessionRevision();

  reset(instance?: string) {
    this.generation++;
    this.epoch++;
    this.grouped = false;
    this.writing = null;
    this.revision = "";
    this.instance = instance;
    this.session = apiSessionRevision();
  }

  poll() {
    const generation = this.generation;
    const requested = this.session === apiSessionRevision() ? this.revision : "";
    return {
      query: requested ? `&favoritesRevision=${encodeURIComponent(requested)}` : "",
      apply: (instance: string | undefined, reply: FavoriteReply, publish: Publish) => {
        if (generation !== this.generation) return;
        if (this.instance !== instance || this.session !== apiSessionRevision()) this.reset(instance);
        if (this.writing) return;
        if (Array.isArray(reply.favorites)) {
          publish(reply.favorites);
          this.revision = reply.favoritesRevision ?? "";
          this.grouped = !!this.revision;
        } else if (!requested || !reply.favoritesUnchanged || reply.favoritesRevision !== requested) {
          this.revision = "";
        }
      },
    };
  }

  // Serialize local taps. A poll begun before or during a write cannot
  // publish over the authoritative list returned by the write.
  async change(ids: string[], favorite: boolean, publish: Publish) {
    const gameIds = [...new Set(ids)];
    if (!gameIds.length) return false;
    const epoch = this.epoch;
    const current = () => epoch === this.epoch && this.session === apiSessionRevision();
    const previous = this.writing;
    const save = async () => {
      if (previous) await previous.catch(() => false);
      if (!current()) return false;
      const batch = this.grouped && !favorite && gameIds.length > 1;
      let result: FavoriteList | undefined;
      try {
        if (batch) {
          result = await requestFavorites({ gameIds, favorite: false });
        } else {
          for (const gameId of gameIds) {
            if (!current()) return false;
            result = await requestFavorites({ gameId, favorite });
          }
        }
      } catch (error) {
        if (!current()) return false;
        this.revision = "";
        // A legacy service may already have saved some removals. Reconcile
        // once, falling back to the last confirmed result if the read fails.
        if (!batch && gameIds.length > 1) {
          const saved = await requestFavorites().catch(() => result);
          if (saved && current()) publish(saved.favorites);
        }
        throw error;
      }
      if (!current() || !result) return false;
      publish(result.favorites);
      this.revision = result.favoritesRevision ?? "";
      this.grouped = !!this.revision;
      return true;
    };
    const request = save();
    this.writing = request;
    try {
      return await request;
    } finally {
      if (this.writing === request) {
        this.writing = null;
        this.generation++;
      }
    }
  }
}
