# U1 · Browsing and discovery

[System index](../README.md) · [Plan](../PLAN.md) · [Host profile](../PROFILE.md)

Paths from repository root. Static review. Checks below are proposed.

<a id="u11"></a>

## U1.1 · Defer inactive catalogue sorts

[Source step 23](../PLAN.md#step-23) · 1 system · U1

In [`src/App.tsx:318–324,342–358,373–397`](../../src/App.tsx#L318) both sortedGames and discoverGames run when displayGames changes, even on Library. The page guards protect list growth and metadata requests only. [`src/catalog/qualify.ts:356–405`](../../src/catalog/qualify.ts#L356) scans releases for the size map and sorts all matches. Both output arrays survive between renders. These memos already spare unchanged polls and search edits. Keep the bounded discoverRows selection at :114–136 for hero fallback.

Lazily compute each ordering on its first consuming tab, keeping at most its last valid result per catalogue and criteria. Invalidate on membership changes only for active constraints, and drop obsolete catalogue references. Preserve the underlying tab while details cover it, including list length, scroll and selected add-on. All themes consume Discover, including Crossbar's All games folder. Compare comparator counts and retained arrays on cold Discover and background refresh on Files, then time first Browse and check identical order and back navigation. Deferral moves some cost to first entry.

<a id="u12"></a>

## U1.2 · Reuse completed metadata pages

[Source step 24](../PLAN.md#step-24) · 1 system · U1

[`src/catalog/collect.ts:40–79,88–107`](../../src/catalog/collect.ts#L40) useCatalogueMetadata finds the next missing batch, then maps the entire grown list on each completion. Even previously resolved anchors get fresh objects and mergeInsights calls. Filling B pages at fixed page size can revisit earlier pages quadratically. The existing shared cache already batches and joins network loads ([`src/catalog/metadataCache.ts:59–87`](../../src/catalog/metadataCache.ts#L59)).

Reuse projected rows per page when base game identities, scope, reset, batch membership and actual metadata references match. Rebuild changed pages including retry and deferCover transitions. Evict pages outside the grown list on reset. A flat output still copies references, so compare merge counts, heap and card renders over successive pages, a failed batch retry and catalogue replacement. Verify identical cover priority and no extra requests.

<a id="u13"></a>

## U1.3 · Remove grouped favourites in one operation

[Source step 62](../PLAN.md#step-62) · 3 systems · U1, R1, R2

[`src/App.tsx:271–278`](../../src/App.tsx#L271) setFavorite awaits one removal per saved alias of the grouped game. Each [`src/useOrbit.ts:315–320`](../../src/useOrbit.ts#L315) favorite discards the returned list, shows a notice, waits for polling and refreshes. [`crates/orbit-archive/src/backend/http_favorites.rs:16–18`](../../crates/orbit-archive/src/backend/http_favorites.rs#L16) returns the full list per mutation. This multiplies requests only for multiple matching aliases.

Collect unique matching saved IDs first. Add bounded multi-remove to the same route with the same authorization, validate the whole input, persist once and publish one list and notice. Sequence against older polls so they cannot restore deleted IDs. Keep single-ID compatibility and coalesce refresh even on legacy fallback, reconciling partial failures. Compare POST, save and refresh counts for one versus several aliases, unrelated favourites, concurrent polls and failed persistence. Coordinate with R1 snapshot and R2 write changes as one saving.

<details>
<summary>File inventory · 13 primary files</summary>

**`src`**

[App.tsx](../../src/App.tsx) · [FavoriteNotice.tsx](../../src/FavoriteNotice.tsx) · [GameCardHover.tsx](../../src/GameCardHover.tsx) · [GameRail.tsx](../../src/GameRail.tsx) · [GameTitle.tsx](../../src/GameTitle.tsx) · [collection.ts](../../src/collection.ts) · [game-card-hover.css](../../src/game-card-hover.css) · [infiniteList.ts](../../src/infiniteList.ts) · [railWindow.ts](../../src/railWindow.ts)

**`src/catalog`**

[categorize.ts](../../src/catalog/categorize.ts) · [collect.ts](../../src/catalog/collect.ts) · [metadataCache.ts](../../src/catalog/metadataCache.ts) · [qualify.ts](../../src/catalog/qualify.ts)

</details>
