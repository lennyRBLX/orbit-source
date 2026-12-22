# C2 · Metadata, sources and mirrors

[System index](../README.md) · [Plan](../PLAN.md) · [Host profile](../PROFILE.md)

Paths start in `crates/orbit-archive/src/backend/`. Static findings, with proposed measurements.

<a id="c21"></a>

## C2.1 · Combine metadata lookup and scheduling

[Source step 06](../PLAN.md#step-06) · 1 system · C2

[`remote_metadata_view.rs:168–185`](../../crates/orbit-archive/src/backend/remote_metadata_view.rs#L168) (`Options::add`) asks for a completed row, then enqueues eligible misses. [`remote_metadata.rs:20,112–163,281–289`](../../crates/orbit-archive/src/backend/remote_metadata.rs#L20) locks and scans up to 512 entries twice, even for already queued work. Give Cache one lookup-or-enqueue operation that records an eviction candidate while searching, returns the current phase and applies wake/invalidation effects after unlock. Keep read-only calls for ineligible routes and preserve pending state on exhaustion. Compare lock acquisitions and slots visited per multi-mirror response, including expiry and repeated pending polls.

<a id="c22"></a>

## C2.2 · Release expired probe bodies during idle periods

[Source step 07](../PLAN.md#step-07) · 1 system · C2

[`remote_probe.rs:32–33,166–244`](../../crates/orbit-archive/src/backend/remote_probe.rs#L32) (`cached_metadata`) coalesces matching requests. The 30-second TTL prevents hits but never clears the Arc until slot replacement. Up to eight responses can remain resident after browsing. Sweep expired Ready slots during existing worker maintenance ([`remote_metadata.rs:577,654`](../../crates/orbit-archive/src/backend/remote_metadata.rs#L577)), scheduling the next expiry if workers would otherwise sleep indefinitely. Avoid polling, leave Loading entries alone and drop removed Arcs outside the mutex. Compare idle retained body capacity and worker wakeups, including a reader holding an older Arc.

<a id="c23"></a>

## C2.3 · Share public item listings across Archive files

[Source step 07](../PLAN.md#step-07) · 1 system · C2

[`remote_probe.rs:483,612–640,662–671`](../../crates/orbit-archive/src/backend/remote_probe.rs#L483) (`ArchiveItem::parse`, `archive_file`, `archive_metadata`) strips the selected filename to build the same item metadata URL, then fetches and parses it for each selection. For uncancelled metadata-only requests, reuse the bounded public response cache at line 183 keyed by the constructed URL and range=false. Keep per-file selection, current account checks and fresh cancellable download resolution. Never insert signed-in responses. Compare GETs and cache evictions for sibling files, including restricted, ambiguous, missing and truncated listings.

Transport overlap with D3. [`remote_fetch.rs:119–138`](../../crates/orbit-archive/src/backend/remote_fetch.rs#L119) and [`transfer_curl.rs:504–513,566,993–1009`](../../crates/orbit-archive/src/backend/transfer_curl.rs#L504) already support an exclusive PSPKG session and public pool attachment. A new wrapper alone does not imply a new socket. Measure connections separately from GETs.

<a id="c24"></a>

## C2.4 · Reduce allocation for small captured pages

[Source step 56](../PLAN.md#step-56) · 2 systems · C2, C4

[`remote_capture.rs:17,209–239`](../../crates/orbit-archive/src/backend/remote_capture.rs#L17) (`Capture::data`) allocates 1 MiB plus a terminator on the first collected chunk regardless of size. This affects both cached probes and browser provider metadata ([`remote_public.rs:187`](../../crates/orbit-archive/src/backend/remote_public.rs#L187)). Start small and grow to a capped capacity while retaining the exact limit, termination, sample and truncation behavior. Track capacity in the owning capture and reset it on redirects. For sensitive pages preserve wiping on growth and release ([`remote_fetch.rs:356`](../../crates/orbit-archive/src/backend/remote_fetch.rs#L356)), or retain fixed storage there. Compare allocated capacity separately from resident memory on small pages, redirects, allocation failure and exact-limit input. Complementary to C2.2, which addresses lifetime.

<details>
<summary>File inventory · 30 primary files</summary>

**`backend`**

[pspkg.h](../../backend/pspkg.h) · [remote_metadata_fields.h](../../backend/remote_metadata_fields.h) · [remote_sources.h](../../backend/remote_sources.h)

**`crates/orbit-archive/src/backend`**

[providers.rs](../../crates/orbit-archive/src/backend/providers.rs) · [pspkg_mirrors.rs](../../crates/orbit-archive/src/backend/pspkg_mirrors.rs) · [pspkg_sources.rs](../../crates/orbit-archive/src/backend/pspkg_sources.rs) · [remote_capture.rs](../../crates/orbit-archive/src/backend/remote_capture.rs) · [remote_catalog.rs](../../crates/orbit-archive/src/backend/remote_catalog.rs) · [remote_diagnostics.rs](../../crates/orbit-archive/src/backend/remote_diagnostics.rs) · [remote_fetch.rs](../../crates/orbit-archive/src/backend/remote_fetch.rs) · [remote_file.rs](../../crates/orbit-archive/src/backend/remote_file.rs) · [remote_handoff.rs](../../crates/orbit-archive/src/backend/remote_handoff.rs) · [remote_html.rs](../../crates/orbit-archive/src/backend/remote_html.rs) · [remote_map.rs](../../crates/orbit-archive/src/backend/remote_map.rs) · [remote_markup.rs](../../crates/orbit-archive/src/backend/remote_markup.rs) · [remote_metadata.rs](../../crates/orbit-archive/src/backend/remote_metadata.rs) · [remote_metadata_view.rs](../../crates/orbit-archive/src/backend/remote_metadata_view.rs) · [remote_mirrors.rs](../../crates/orbit-archive/src/backend/remote_mirrors.rs) · [remote_patches.rs](../../crates/orbit-archive/src/backend/remote_patches.rs) · [remote_probe.rs](../../crates/orbit-archive/src/backend/remote_probe.rs) · [remote_pspkg_listing.rs](../../crates/orbit-archive/src/backend/remote_pspkg_listing.rs) · [remote_public.rs](../../crates/orbit-archive/src/backend/remote_public.rs) · [remote_release.rs](../../crates/orbit-archive/src/backend/remote_release.rs) · [remote_routes.rs](../../crates/orbit-archive/src/backend/remote_routes.rs) · [remote_saved.rs](../../crates/orbit-archive/src/backend/remote_saved.rs) · [remote_status.rs](../../crates/orbit-archive/src/backend/remote_status.rs) · [remote_url.rs](../../crates/orbit-archive/src/backend/remote_url.rs)

**`crates/orbit-archive/src/pspkg`**

[content.rs](../../crates/orbit-archive/src/pspkg/content.rs) · [ffi.rs](../../crates/orbit-archive/src/pspkg/ffi.rs) · [mod.rs](../../crates/orbit-archive/src/pspkg/mod.rs)

</details>
