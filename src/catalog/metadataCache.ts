import { apiSessionRevision } from "../api";
import type { System } from "../types";

export const METADATA_BATCH_SIZE = 32;

type MetadataIdentity = Pick<System, "version" | "instanceId" | "catalogueRevision" | "remoteGeneration" | "paired">;

export function metadataScope(system: MetadataIdentity | null, includeRemote = true) {
  return JSON.stringify([system?.version, system?.instanceId, system?.catalogueRevision,
    includeRemote ? system?.remoteGeneration : undefined, system?.paired, apiSessionRevision()]);
}

type Batch<T> = Map<string, T | Error>;
type Pending<T> = {
  resolve: (value: T | undefined) => void;
  reject: (reason: unknown) => void;
};

// Each consumer gets the rows it asked for. Requests in the same turn share a
// batch, and moving between views leaves already-issued batches free to finish.
export function createMetadataCache<T>(
  fetchBatch: (ids: string[]) => Promise<Batch<T>>,
  cacheFor: (row: T | undefined) => number,
  limit: number,
) {
  const recent = new Map<string, { row: T | undefined; expires: number }>();
  const inFlight = new Map<string, Promise<T | undefined>>();
  const queued = new Map<string, Map<string, Pending<T>>>();
  const cacheKey = (scope: string, id: string) => JSON.stringify([scope, id]);

  async function run(scope: string, batch: [string, Pending<T>][]) {
    try {
      const rows = await fetchBatch(batch.map(([id]) => id));
      for (const [id, request] of batch) {
        const row = rows.get(id);
        if (row instanceof Error) {
          request.reject(row);
          continue;
        }
        const lifetime = cacheFor(row);
        if (lifetime) {
          recent.set(cacheKey(scope, id), { row, expires: Date.now() + lifetime });
          if (recent.size > limit) recent.delete(recent.keys().next().value!);
        }
        request.resolve(row);
      }
    } catch (error) {
      for (const [, request] of batch) request.reject(error);
    } finally {
      for (const [id] of batch) inFlight.delete(cacheKey(scope, id));
    }
  }

  function peek(scope: string, id: string) {
    const hit = recent.get(cacheKey(scope, id));
    return hit && hit.expires > Date.now() ? hit : undefined;
  }

  function load(scope: string, id: string): Promise<T | undefined> {
    const key = cacheKey(scope, id);
    const hit = peek(scope, id);
    recent.delete(key);
    if (hit) {
      recent.set(key, hit);
      return Promise.resolve(hit.row);
    }
    const started = inFlight.get(key);
    if (started) return started;
    let batch = queued.get(scope);
    if (!batch) {
      const pending = new Map<string, Pending<T>>();
      batch = pending;
      queued.set(scope, pending);
      queueMicrotask(() => {
        queued.delete(scope);
        const requests = [...pending];
        for (let offset = 0; offset < requests.length; offset += METADATA_BATCH_SIZE) {
          void run(scope, requests.slice(offset, offset + METADATA_BATCH_SIZE));
        }
      });
    }
    const request = new Promise<T | undefined>((resolve, reject) => batch.set(id, { resolve, reject }));
    inFlight.set(key, request);
    return request;
  }

  return { peek, load };
}
