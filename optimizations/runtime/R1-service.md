# R1 · HTTP service, pairing and polling

[System index](../README.md) · [Plan](../PLAN.md) · [Host profile](../PROFILE.md)

Rust basenames resolve under `crates/orbit-archive/src/backend/`. Other paths start at the repository root.

<a id="r11"></a>

## R1.1 · Avoid discarded snapshot copies

[Source step 01](../PLAN.md#step-01) · 1 system · R1

[`src/useSnapshot.ts:10`](../../src/useSnapshot.ts#L10) calls `shareSnapshot` in [`src/snapshot.ts:15–34`](../../src/snapshot.ts#L15). For freshly parsed but equal nested JSON, the first reused child triggers a spread of the entire incoming parent. Equality then returns the old parent, discarding the copy. Dense arrays also allocate two key lists.

The [host profile](../PROFILE.md) measured 16.60 ms median CPU for a full equal catalogue, with a second replay at 21.78 ms. Defer copying until the parent is known to differ. On its first differing child, copy only if any prior child needs substitution, taking that equal prefix from the previous object. Keep lazy substitution for later children. Use length and indexed iteration for dense JSON arrays. Preserve key deletion, reordered object keys, new keys, nulls and immutability. Compare allocations and CPU on repeated identical activity responses and changes at either end of a jobs array. Check unchanged branch identity and changed values against the current implementation.

<a id="r12"></a>

## R1.2 · Omit unchanged favorites from activity

[Source step 61](../PLAN.md#step-61) · 3 systems · R1, R2, S2

[`src/useOrbit.ts:108–111,154–173,209`](../../src/useOrbit.ts#L108) already batches paired activity and conditionally requests bundles. The four parallel GETs are a compatibility fallback. But [`http_routes.rs:130–153`](../../crates/orbit-archive/src/backend/http_routes.rs#L130) (`append_activity`) rebuilds favorites under OrbitLock on every authorized activity poll, including transfer-only changes.

Return an instance-scoped favorites revision alongside the list. Accept the last applied revision on this same request and explicitly indicate unchanged only on a match after authorization. Capture list and revision together, bump on every successful mutation or restore, and forget on unpair, restart or missing local data. Keep full responses for older clients. Compare lock time, bytes and list builds during idle polls, concurrent edits and re-pairing. Coordinate with R2 persistence, without using whole-state save counts as favorites revisions.

<a id="r13"></a>

## R1.3 · Validate each catalogue projection separately

[Source step 63](../PLAN.md#step-63) · 3 systems · C1, C2, R1

[`src/useOrbit.ts:25–29,61–90`](../../src/useOrbit.ts#L25) already skips a loaded version, instance, catalogue revision, firmware and remote generation match, shares in-flight requests and throttles provider changes. A remote generation bump still refetches **both** lists and runs both through groupGames and shareSnapshot. [`remote_metadata.rs:240–261`](../../crates/orbit-archive/src/backend/remote_metadata.rs#L240) invalidates the view on provider changes. [`catalog_view.rs:55–68,191–220,251–259`](../../crates/orbit-archive/src/backend/catalog_view.rs#L55) caches plain and compressed responses but shares invalidation across both slots. Revision alone would miss mirror changes.

Coordinate one change with C1/C2. Track separate view revisions for games and add-ons, marking both dirty on replacements, firmware or uncertain dependencies and marking one only where mirror and provider effects are provably confined. Expose these in /system and bind each returned body to its captured revision. Reuse matching lists before requesting, parsing or grouping. Commit a coherent pair only after required fetches succeed. Keep abort, retry, older-service fallback and the existing 404 handling. Compare GET counts, transferred bytes and grouping time on idle, games-only, add-ons-only and mixed updates. Race a replacement against both requests and verify stale replies cannot win.

<details>
<summary>File inventory · 19 primary files</summary>

**`backend`**

[api.c](../../backend/api.c) · [orbit.h](../../backend/orbit.h)

**`config`**

[network.json](../../config/network.json)

**`crates/orbit-archive/src/backend`**

[http.rs](../../crates/orbit-archive/src/backend/http.rs) · [http_listener.rs](../../crates/orbit-archive/src/backend/http_listener.rs) · [http_pairing.rs](../../crates/orbit-archive/src/backend/http_pairing.rs) · [http_response.rs](../../crates/orbit-archive/src/backend/http_response.rs) · [http_routes.rs](../../crates/orbit-archive/src/backend/http_routes.rs) · [http_settings.rs](../../crates/orbit-archive/src/backend/http_settings.rs) · [http_system.rs](../../crates/orbit-archive/src/backend/http_system.rs) · [mod.rs](../../crates/orbit-archive/src/backend/mod.rs) · [service.rs](../../crates/orbit-archive/src/backend/service.rs) · [text.rs](../../crates/orbit-archive/src/backend/text.rs)

**`src`**

[Pairing.tsx](../../src/Pairing.tsx) · [api.ts](../../src/api.ts) · [snapshot.ts](../../src/snapshot.ts) · [useOrbit.ts](../../src/useOrbit.ts) · [useSnapshot.ts](../../src/useSnapshot.ts) · [useVisiblePolling.ts](../../src/useVisiblePolling.ts)

</details>
