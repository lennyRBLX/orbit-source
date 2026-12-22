import type { LibrarySnapshot } from "./types";

type Inventory = Pick<LibrarySnapshot, "games" | "capabilities">;
export type InventoryReply = Omit<LibrarySnapshot, keyof Inventory> & Partial<Inventory> & {
  inventoryRevision?: string;
  inventoryUnchanged?: boolean;
};

// Only the inventory is conditional. The current action, job, replacement,
// scan state and next refresh deadline always come from this reply.
export function restoreInventory(reply: InventoryReply, previous: LibrarySnapshot | null, requested?: string): LibrarySnapshot | null {
  const { inventoryRevision, inventoryUnchanged, games, capabilities, ...status } = reply;
  if (Array.isArray(games) && Array.isArray(capabilities)) return { ...status, games, capabilities };
  if (inventoryUnchanged !== true || !previous || !requested || inventoryRevision !== requested) return null;
  return { ...status, games: previous.games, capabilities: previous.capabilities };
}

// API responses are JSON. Keep unchanged branches so polling does not invalidate
// the catalogue/collection views when only a clock or a transfer changed.
export function shareSnapshot<T>(previous: T, next: T): T {
  if (Object.is(previous, next)) return previous;
  if (
    !previous ||
    !next ||
    typeof previous !== "object" ||
    typeof next !== "object" ||
    Array.isArray(previous) !== Array.isArray(next)
  )
    return next;
  // JSON arrays are dense. Don't enumerate their keys or allocate a copy
  // until a change actually requires a new parent with shared children.
  if (Array.isArray(previous) && Array.isArray(next)) {
    let equal = previous.length === next.length;
    let result: unknown[] = next;
    let reuse = false;
    for (let i = 0, end = Math.min(previous.length, next.length); i < end; i++) {
      const value = shareSnapshot(previous[i], next[i]);
      equal &&= Object.is(value, previous[i]);
      if (!equal && result === next && (reuse || !Object.is(value, next[i]))) {
        result = next.slice();
        if (reuse) for (let j = 0; j < i; j++) result[j] = previous[j];
      }
      if (result !== next) result[i] = value;
      else if (!Object.is(value, next[i])) reuse = true;
    }
    return equal ? previous : (result as T);
  }

  const old = previous as Record<string, unknown>;
  const incoming = next as Record<string, unknown>;
  const keys = Object.keys(incoming);
  let equal = Object.keys(old).length === keys.length;
  let result = incoming;
  let reuse = false;
  for (let i = 0; i < keys.length; i++) {
    const key = keys[i];
    const present = Object.prototype.hasOwnProperty.call(old, key);
    const value = present ? shareSnapshot(old[key], incoming[key]) : incoming[key];
    equal &&= present && Object.is(value, old[key]);
    if (!equal && result === incoming && (reuse || !Object.is(value, incoming[key]))) {
      result = { ...incoming };
      if (reuse) for (let j = 0; j < i; j++) result[keys[j]] = old[keys[j]];
    }
    if (result !== incoming) result[key] = value;
    else if (!Object.is(value, incoming[key])) reuse = true;
  }
  return equal ? previous : (result as T);
}

// The server reports whole seconds remaining. Preserve the deadline across
// polls instead of moving it (and rerendering) for network/rounding jitter.
export function refreshDeadline(
  previous: number,
  remaining: number,
  now: number,
): number {
  if (remaining <= 0) return 0;
  const next = now + remaining * 1000;
  return previous > now && Math.abs(previous - next) < 1500 ? previous : next;
}
