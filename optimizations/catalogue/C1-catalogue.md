# C1 · Catalogue decoding, indexing and views

[System index](../README.md) · [Plan](../PLAN.md) · [Host profile](../PROFILE.md)

Paths start in `crates/orbit-archive/src/backend/`. Static findings, with proposed measurements.

<a id="c12"></a>

## C1.2 · Retire obsolete views before rebuilding

[Source step 08](../PLAN.md#step-08) · 1 system · C1

[Invalidation](../../crates/orbit-archive/src/backend/catalog_view.rs#L251) advances the generation while the two cache slots still own the old plain and gzip bodies. On a miss, [response_body](../../crates/orbit-archive/src/backend/catalog_view.rs#L191) keeps the old slot through [snapshot capture and rendering](../../crates/orbit-archive/src/backend/catalog_view.rs#L134). The next publication replaces it only if the generation is still current. An unused slot can retain obsolete bytes until another request or shutdown.

Detach slots from obsolete generations before allocating the next snapshot. Drop the cache's Arc references outside both locks, then recheck the full key, including firmware, before capturing. Keep any live response's independent Arc valid. Preserve plain fallback and avoid discarding a freshly published matching view if the generation changes during the operation. Measure retained capacities before and after a refresh with both slots populated, only one list requested, a failed render and a slow reader holding the previous body. Extend the existing snapshot-lifetime fixture.

**Review decision.** The initial suggestion was to coalesce concurrent cold renders. The [daemon](../../backend/api.c#L254) uses an external poll loop, [api_start](../../crates/orbit-archive/src/backend/http_listener.rs#L306) starts one worker and [dispatch](../../crates/orbit-archive/src/backend/http.rs#L122) calls [the catalogue handler](../../crates/orbit-archive/src/backend/http_catalog.rs#L159) synchronously. There is no demonstrated parallel render path in the running service. Avoid adding waiters or another lock. The retained buffers above are the actionable issue.

<a id="c11"></a>

## C1.1 · Deferred · package ownership index

[Outside the queue](../PLAN.md#held) · 1 system · C1

[`catalog_projection.rs:319,423`](../../crates/orbit-archive/src/backend/catalog_projection.rs#L319) calls `location_group` for each group. Outside the ID branch, [`catalog_index.rs:450`](../../crates/orbit-archive/src/backend/catalog_index.rs#L450) (`orbit_catalog_game_by_index`) walks games and JSON package indexes from the start each time. The checked-in publication uses kind 2 for all 4,116 release groups and 1,723 add-on groups, so this scan is dormant. Defer until non-ID groups are common. If that happens, build a temporary sorted array of (index ID, platform, game ordinal) after games load, sized from the checked count at [`catalog_index.rs:238`](../../crates/orbit-archive/src/backend/catalog_index.rs#L238). Lower-bound lookup preserves first-match order. Keep the owner check and release the array after decoding. Compare lookup counts, decode time and peak bytes on a large late-match fixture with duplicates, missing keys and wrong owners.

<a id="c13"></a>

## C1.3 · Stream the cache replacement

[Source step 49](../PLAN.md#step-49) · 2 systems · C1, R2

[`catalog_refresh.rs:248–260,166–178`](../../crates/orbit-archive/src/backend/catalog_refresh.rs#L248) (`load_remote`, `write_cache`) retains the downloaded parts and decoded archive while copying the entire wire payload into another Vec. Add a slice writer under [`state_file.rs:77`](../../crates/orbit-archive/src/backend/state_file.rs#L77) (`replace_and_sync`), keeping its single-buffer API as a wrapper. Write a small length header then borrowed slices to the same temporary file. Preserve full writes, sync, atomic rename, queue save and publication order. Compare peak allocations and byte identity, including short writes and a failed replace.

**Review of the write path.** For C1.3, [`fs.rs:214–225`](../../crates/orbit-archive/src/backend/fs.rs#L214) accepts a file already positioned for writing. In state_file, write the header and all but the last slice with write_all, then pass the last slice to the existing write_and_rename. This preserves its sync, close and rename checks without changing the file API. Use the existing directory sync. Keep the old wrapper for single buffers.

<a id="c15"></a>

## C1.5 · Index title IDs for library artwork

[Source step 50](../PLAN.md#step-50) · 2 systems · C1, S2

[`library_projection.rs:309–317,420,444`](../../crates/orbit-archive/src/backend/library_projection.rs#L309) (artwork, project_game, normalize_inventory) looks up each game's title ID under OrbitLock. [`catalog_index.rs:426–447`](../../crates/orbit-archive/src/backend/catalog_index.rs#L426) (catalog_archive_game_for_title_locked) scans all games and nested titleIds to prove uniqueness on a hit or miss. Build an archive-owned sorted title-ID index on decode with one ordinal per unique ID and an ambiguous marker for distinct owners. Preserve repeated IDs within one game and null on ambiguity. Compare index memory, lock duration and inventory time with duplicate, unique and absent IDs across refresh. This shares [step 50](../PLAN.md#step-50) with [the curated fallback](../storage/S2-library.md#s23). The [profile](../PROFILE.md) found one real multi-owner title ID.

<a id="c14"></a>

## C1.4 · Ruled out · reuse across revisions

[Outside the queue](../PLAN.md#held) · 2 systems · C1, P6

[`catalog_refresh.rs:228–256`](../../crates/orbit-archive/src/backend/catalog_refresh.rs#L228) (load_remote) already uses one Easy and skips an identical manifest. Every newer revision fetches all four parts. [`catalog_wire.rs:214–218`](../../crates/orbit-archive/src/backend/catalog_wire.rs#L214) sets the expected revision for each part. [`../catalog_wire.rs:105–145`](../../crates/orbit-archive/src/catalog_wire.rs#L105) (header, visit_package) requires exact equality. Even unchanged rows need new wire bytes. Keep existing validation and all four fetches. Only reconsider if P6 introduces independently versioned parts, then measure GETs and verify mixed-revision rejection.

<details>
<summary>File inventory · 18 primary files</summary>

**`backend`**

[catalog.c](../../backend/catalog.c) · [catalog_archive.c](../../backend/catalog_archive.c) · [catalog_archive.h](../../backend/catalog_archive.h) · [catalog_view.c](../../backend/catalog_view.c) · [catalog_view.h](../../backend/catalog_view.h) · [release_fields.h](../../backend/release_fields.h)

**`config`**

[catalog-genres.json](../../config/catalog-genres.json)

**`crates/orbit-archive/src`**

[catalog_wire.rs](../../crates/orbit-archive/src/catalog_wire.rs) · [title_id.rs](../../crates/orbit-archive/src/title_id.rs)

**`crates/orbit-archive/src/backend`**

[catalog.rs](../../crates/orbit-archive/src/backend/catalog.rs) · [catalog_index.rs](../../crates/orbit-archive/src/backend/catalog_index.rs) · [catalog_projection.rs](../../crates/orbit-archive/src/backend/catalog_projection.rs) · [catalog_refresh.rs](../../crates/orbit-archive/src/backend/catalog_refresh.rs) · [catalog_view.rs](../../crates/orbit-archive/src/backend/catalog_view.rs) · [catalog_wire.rs](../../crates/orbit-archive/src/backend/catalog_wire.rs) · [http_catalog.rs](../../crates/orbit-archive/src/backend/http_catalog.rs) · [release.rs](../../crates/orbit-archive/src/backend/release.rs) · [sources.rs](../../crates/orbit-archive/src/backend/sources.rs)

</details>
