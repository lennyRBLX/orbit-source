# S2 · Library inventory and verification

[System index](../README.md) · [Plan](../PLAN.md) · [Host profile](../PROFILE.md)

Static audit of orbit-source. Bare Rust filenames are relative to `crates/orbit-archive/src/backend/`. Other paths start at the repository root. Validation below is proposed.

<a id="s21"></a>

## S2.1 · Reuse size lookups within one inventory refresh

[Source step 17](../PLAN.md#step-17) · 1 system · S2

[`library_worker.rs:308–312`](../../crates/orbit-archive/src/backend/library_worker.rs#L308) calls [`library_projection.rs:677`](../../crates/orbit-archive/src/backend/library_projection.rs#L677) `preserve_sizes` under LibraryLock. Every unknown on-drive size searches previous rows from the start. A disjoint refresh can compare every eligible new row with every old row.

Build a temporary borrowed sourceKey → first old row map on the first eligible lookup, dropping it before inventory replacement. Retain the first row even if its size is absent. Compare key comparisons, temporary bytes and lock duration for shuffled, missing and duplicate keys. Verify ready sizes and offline rows stay untouched.

<a id="s22"></a>

## S2.2 · Stop scanning after an exact directory match

[Source step 18](../PLAN.md#step-18) · 1 system · S2

[`game_verify.rs:436–447`](../../crates/orbit-archive/src/backend/game_verify.rs#L436) `correction` can resolve both root and local references. Each component invokes `find_name` (355–404), which continues enumerating after finding an exact byte match, although exact always wins. Extra visits consume the scan's name budget.

Return Found immediately for exact names, retaining full scans for folded-only candidates and ambiguity. Keep cancellation, limits, stat and device checks. A late enumeration error would no longer be observed here, so retain independent walk completeness and repair reinspection. Compare name visits and repair eligibility with early exact hits, ambiguous variants, missing files and cancellation in the existing verify/repair fixture.

<a id="s23"></a>

## S2.3 · Index curated title fallback

[Source step 50](../PLAN.md#step-50) · 2 systems · C1, S2

[`library_projection.rs:309–331`](../../crates/orbit-archive/src/backend/library_projection.rs#L309) `artwork` acquires OrbitLock and linearly searches curated releases by title for each call (420, 668–674), even when an archive game supplies the cover. The archive lookup is separate.

Expose a first-release-by-title lookup from the catalogue generation, reusing a compatible index where available. Store offsets or generation-bound references, retire them with the catalogue and preserve first-match, title and icon fallback rules. Compare locked lookup time and index memory for misses, duplicate titles and a catalogue swap. Coordinate with C1 before adding an index.

<a id="s24"></a>

## S2.4 · Omit unchanged inventory from status polls

[Source step 61](../PLAN.md#step-61) · 3 systems · R1, R2, S2

[`src/useLibrary.ts:19–47,90–92`](../../src/useLibrary.ts#L19) shares outstanding automatic reads and polls visible inventory every 2 or 8 seconds. [`library_view.rs:201–285`](../../crates/orbit-archive/src/backend/library_view.rs#L201) `snapshot` deep-copies games and capabilities even when only job progress changes.

Accept an optional client inventory revision and omit those two fields on an exact match. Advance the revision on every change including size patches and capabilities, scope it to server lifetime, and send complete snapshots on missing revision or manual refresh. Retain status, action, replacement, refresh scheduling and pairing epoch checks. Compare payload bytes, deep copies and render counts while idle and during jobs. Check reconnects and older clients. Coordinate the response convention with R1. S1.3 instead removes a separate in-process caller.

<details>
<summary>File inventory · 32 primary files</summary>

**`backend`**

[game_verify.h](../../backend/game_verify.h) · [library.c](../../backend/library.c) · [library_catalog_access.c](../../backend/library_catalog_access.c) · [library_replacement.c](../../backend/library_replacement.c) · [library_replacement.h](../../backend/library_replacement.h) · [library_verify.c](../../backend/library_verify.c) · [library_verify.h](../../backend/library_verify.h) · [library_versions.h](../../backend/library_versions.h)

**`crates/orbit-archive/src`**

[library_version.rs](../../crates/orbit-archive/src/library_version.rs)

**`crates/orbit-archive/src/backend`**

[game_verify.rs](../../crates/orbit-archive/src/backend/game_verify.rs) · [library_command.rs](../../crates/orbit-archive/src/backend/library_command.rs) · [library_installed.rs](../../crates/orbit-archive/src/backend/library_installed.rs) · [library_projection.rs](../../crates/orbit-archive/src/backend/library_projection.rs) · [library_refresh.rs](../../crates/orbit-archive/src/backend/library_refresh.rs) · [library_replace_command.rs](../../crates/orbit-archive/src/backend/library_replace_command.rs) · [library_replacement.rs](../../crates/orbit-archive/src/backend/library_replacement.rs) · [library_reservation.rs](../../crates/orbit-archive/src/backend/library_reservation.rs) · [library_state.rs](../../crates/orbit-archive/src/backend/library_state.rs) · [library_storage_job.rs](../../crates/orbit-archive/src/backend/library_storage_job.rs) · [library_verify.rs](../../crates/orbit-archive/src/backend/library_verify.rs) · [library_versions.rs](../../crates/orbit-archive/src/backend/library_versions.rs) · [library_view.rs](../../crates/orbit-archive/src/backend/library_view.rs) · [library_worker.rs](../../crates/orbit-archive/src/backend/library_worker.rs)

**`src`**

[GameVerification.tsx](../../src/GameVerification.tsx) · [Library.tsx](../../src/Library.tsx) · [LibraryActions.tsx](../../src/LibraryActions.tsx) · [LibraryStorageFacts.tsx](../../src/LibraryStorageFacts.tsx) · [LibraryVersions.tsx](../../src/LibraryVersions.tsx) · [libraryStatus.ts](../../src/libraryStatus.ts) · [useLibrary.ts](../../src/useLibrary.ts)

**`src/interfaces`**

[CrossbarLibrary.tsx](../../src/interfaces/CrossbarLibrary.tsx) · [PanoramaLibrary.tsx](../../src/interfaces/PanoramaLibrary.tsx)

</details>
