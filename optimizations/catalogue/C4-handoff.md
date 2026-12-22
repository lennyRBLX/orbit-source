# C4 · Browser handoff and provider choices

[System index](../README.md) · [Plan](../PLAN.md) · [Host profile](../PROFILE.md)

Paths start in `crates/orbit-archive/src/backend/`. Static findings, with proposed measurements.

<a id="c41"></a>

## C4.1 · Hold only populated route results

[Source step 11](../PLAN.md#step-11) · 1 system · C4

[`browser_collection.rs:474–539,698–709`](../../crates/orbit-archive/src/backend/browser_collection.rs#L474) (`resolve_routes`, `fetch`) allocates a Verified slot containing a 2,048-byte array per link, even when no cookie handle exists. Each batch separately allocates output arrays. At the 256-choice cap (line 40), the inline arrays alone account for 512 KiB of vector storage. Store a reason plus an optional owned, scrubbed route sized to the actual successful output. Use an empty result set without cookies and reuse bounded batch scratch. Preserve index association, distinguish no result from an empty route, and scrub on cancellation. Compare peak allocation and choice order for all-public, mixed and expired sessions.

<a id="c42"></a>

## C4.2 · Share provider metadata within one collection

[Source step 57](../PLAN.md#step-57) · 2 systems · C2, C4

[`browser_collection.rs:209–244,559–575,702–729`](../../crates/orbit-archive/src/backend/browser_collection.rs#L209) keeps editions and kinds distinct and calls enrich before mirror merging. Different intermediates can resolve to the same provider page. Each successful provider branch calls [`remote_public.rs:187–232`](../../crates/orbit-archive/src/backend/remote_public.rs#L187) (`remote_pspkg_provider_metadata`) which probes anew with an empty release. Memoize successful metadata for identical final public page URLs within this collection, applying it separately to each choice. Keep raw file checks, account-dependent pages, challenges and failures separate. Clear on cancellation and scrub route keys. Compare page GETs and choice identity for converging links. Keep this separate from C2.3's public Archive item cache.

Existing batching matters. [`remote_handoff.rs:565–627`](../../crates/orbit-archive/src/backend/remote_handoff.rs#L565) (`verified_batch`) reuses the listing session and overlaps countdowns. Preserve its retry and cancellation semantics. This change only targets subsequent metadata calls.

<a id="c43"></a>

## C4.3 · Reuse validated patch data across consumers

[Source step 64](../PLAN.md#step-64) · 3 systems · C2, C3, C4

[`browser_collection.rs:720–729`](../../crates/orbit-archive/src/backend/browser_collection.rs#L720) calls [`remote_patches.rs:449–497`](../../crates/orbit-archive/src/backend/remote_patches.rs#L449) (`remote_pspkg_patch_metadata`) which already groups choices by title. `Service::title` at lines 134–165 loads a page and patch list. `remote_patch_latest_version` at line 360 repeats both when [`artwork_transport.rs:233`](../../crates/orbit-archive/src/backend/artwork_transport.rs#L233) requests the same title. Cache a bounded, short-lived projection of validated patch rows by origin, platform and title ID. Populate from enrichment first so a version-only lookup can reuse rows without losing name or region for later choices. Keep version matching per consumer and never retain form keys. Respect cancellation, freshness and the existing enrichment deadline. Compare upstream calls and latest versus selected version correctness across repeated opens, platform changes and invalid replies.

<details>
<summary>File inventory · 19 primary files</summary>

**`backend`**

[browser.c](../../backend/browser.c) · [browser_platform.c](../../backend/browser_platform.c) · [browser_platform.h](../../backend/browser_platform.h) · [browser_scan.h](../../backend/browser_scan.h)

**`crates/orbit-archive/src/backend`**

[browser_agent.rs](../../crates/orbit-archive/src/backend/browser_agent.rs) · [browser_capture.rs](../../crates/orbit-archive/src/backend/browser_capture.rs) · [browser_collection.rs](../../crates/orbit-archive/src/backend/browser_collection.rs) · [browser_handoff.rs](../../crates/orbit-archive/src/backend/browser_handoff.rs) · [browser_lifecycle.rs](../../crates/orbit-archive/src/backend/browser_lifecycle.rs) · [browser_match.rs](../../crates/orbit-archive/src/backend/browser_match.rs) · [browser_pspkg.rs](../../crates/orbit-archive/src/backend/browser_pspkg.rs) · [browser_queue.rs](../../crates/orbit-archive/src/backend/browser_queue.rs) · [browser_scan.rs](../../crates/orbit-archive/src/backend/browser_scan.rs) · [browser_services.rs](../../crates/orbit-archive/src/backend/browser_services.rs) · [browser_session.rs](../../crates/orbit-archive/src/backend/browser_session.rs) · [browser_worker.rs](../../crates/orbit-archive/src/backend/browser_worker.rs) · [ps5_browser.rs](../../crates/orbit-archive/src/backend/ps5_browser.rs)

**`src`**

[BrowserNotice.tsx](../../src/BrowserNotice.tsx) · [browserHandoff.ts](../../src/browserHandoff.ts)

</details>
