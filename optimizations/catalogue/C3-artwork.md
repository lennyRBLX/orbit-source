# C3 · Artwork delivery and caching

[System index](../README.md) · [Plan](../PLAN.md) · [Host profile](../PROFILE.md)

Rust paths start in `crates/orbit-archive/src/backend/`. Web paths start at repo root. Static findings, with proposed measurements.

<a id="c32"></a>

## C3.2 · Retire idle object URLs on expiry

[Source step 09](../PLAN.md#step-09) · 1 system · C3

[`src/artworkCache.ts:19–51,85–96,147–155`](../../src/artworkCache.ts#L19) limits recent artwork to 96 entries and 16 MiB. Expiry hides a URL but only reacquiring that key or capacity eviction removes it. Use one timer for the oldest idle deadline, sweeping in release order via removeEntry and skipping active leases. Recheck refs and idleSince after tab suspension. Verify revoked URL counts with a fake clock, reacquisition, decode rejection and a stationary page. This adds timer work only while idle images exist.

<a id="c31"></a>

## C3.1 · Grow image buffers in bounded steps

[Source step 10](../PLAN.md#step-10) · 1 system · C3

[`artwork_transport.rs:35–50,193–228`](../../crates/orbit-archive/src/backend/artwork_transport.rs#L35) (`Body::append`, `fetch`) reserves exactly the next callback's bytes. Fragmented bodies can repeatedly reallocate and copy. Grow geometrically up to HEADER + MAX_BYTES with checked arithmetic, still rejecting oversized input. Charge retained capacity to the ready and sending budget ([`artwork.rs:72,188–194,354,393`](../../crates/orbit-archive/src/backend/artwork.rs#L72)), keeping HTTP length and RawBody ownership unchanged. Compare allocation count and peak capacity with fragmented, over-limit and aborted images. More spare capacity can reduce the number of ready images retained.

<a id="c33"></a>

## C3.3 · Combine pending status polls

[Source step 58](../PLAN.md#step-58) · 2 systems · C3, R1

[`src/artworkCache.ts:65–83,106–145`](../../src/artworkCache.ts#L65) already limits concurrency, shares leases and backs off. Each distinct pending image still sends its own GET. [`http_routes.rs:225–238`](../../crates/orbit-archive/src/backend/http_routes.rs#L225) enters [`artwork.rs:448–507`](../../crates/orbit-archive/src/backend/artwork.rs#L448) and resolves candidates again before checking state. For non-archive games this can repeat locked scans in [`artwork_catalog.rs:214–274`](../../crates/orbit-archive/src/backend/artwork_catalog.rs#L214) (search, curated_urls).

Return an opaque, scoped ticket with 202. Combine tickets already due into one bounded status query. Update last-poll time for pending entries and leave finished bodies for a normal one-time GET. Keep pairing, generation and candidate validation, cancellation, preview priority and legacy polling. Avoid an extra status hop for single images. Compare browser request counts, lock time and first-visible-image latency on slow grids and fast previews. This reduces local traffic only. Coordinate with R1 routing work.

Transport overlap with D3. Keep the existing worker transport ([`artwork.rs:308`](../../crates/orbit-archive/src/backend/artwork.rs#L308)) and public versus local pool separation ([`transfer_curl.rs:1148`](../../crates/orbit-archive/src/backend/transfer_curl.rs#L1148)).

<details>
<summary>File inventory · 12 primary files</summary>

**`backend`**

[art.c](../../backend/art.c) · [image_format.h](../../backend/image_format.h)

**`crates/orbit-archive/src`**

[image_format.rs](../../crates/orbit-archive/src/image_format.rs)

**`crates/orbit-archive/src/backend`**

[artwork.rs](../../crates/orbit-archive/src/backend/artwork.rs) · [artwork_catalog.rs](../../crates/orbit-archive/src/backend/artwork_catalog.rs) · [artwork_transport.rs](../../crates/orbit-archive/src/backend/artwork_transport.rs)

**`src`**

[Artwork.tsx](../../src/Artwork.tsx) · [Backdrop.tsx](../../src/Backdrop.tsx) · [PlayStationKeyArt.tsx](../../src/PlayStationKeyArt.tsx) · [artworkCache.ts](../../src/artworkCache.ts) · [artworkRoute.ts](../../src/artworkRoute.ts) · [artworkVisibility.ts](../../src/artworkVisibility.ts)

</details>
