# D3 · HTTP connections and validation

[System index](../README.md) · [Plan](../PLAN.md) · [Host profile](../PROFILE.md)

Paths start at `crates/orbit-archive/src/backend/`. Static review only.

<a id="d31"></a>

## D3.1 · Distinguish partial pool initialization from working socket reuse

[Source step 04](../PLAN.md#step-04) · 1 system · D3

[`transfer_curl.rs:981–1086`](../../crates/orbit-archive/src/backend/transfer_curl.rs#L981) secure and share::attach already request process-wide DNS, TLS session and connection sharing. create accepts any successful subset and attach ignores the setopt result. DNS alone can look like successful setup. The sequential test (1576) checks Other and Local. Counting Easy allocations does not measure new sockets.

Retain the per-feature result mask once per pool, check attachment failures and expose aggregate counters in diagnostic builds. Keep the existing fallback. Use simulated option failures and an offline keep-alive fixture to count socket opens for sequential handles, resets, separate pools and overlapping requests. Verify the linked curl build supports the intended concurrent sharing before expanding it. Avoid per-request logs.

**Reuse boundaries** Route::guarded (236) and Easy::new (1244) distinguish Public from Other. Provider requests (566) and remote artwork (1148) use Public, catalogue (323) and updates (794) use Other. Local skips global sharing, although ArtworkTransport (1112) retains its own local handle. Cookies remain scoped. Preserve these boundaries. No extra shared tunnel is indicated. For the distinct private transports, [step 68](../PLAN.md#step-68) shares reset and retirement logic while keeping their sockets separate.

<a id="d32"></a>

## D3.2 · Load Viking browser cookies once per range batch

[Source step 65](../PLAN.md#step-65) · 3 systems · D1, D3, D4

[`transfer_ranges.rs:439`](../../crates/orbit-archive/src/backend/transfer_ranges.rs#L439) Batch::prepare creates an Easy for each nonempty interval. For browser-backed Viking downloads, [`transfer_curl.rs:1290`](../../crates/orbit-archive/src/backend/transfer_curl.rs#L1290) Easy::new calls viking_apply_download ([`viking_session.rs:289`](../../crates/orbit-archive/src/backend/viking_session.rs#L289)), which builds a temporary browser_session (220), reads SQLite ([`viking_cookies.rs:269,325`](../../crates/orbit-archive/src/backend/viking_cookies.rs#L269)) and copies scoped cookies. Socket reuse cannot remove these opens. USB repeats setup for each batch.

Prepare one temporary filtered source per batch and copy its scoped records into each isolated handle. Keep the current user and native/dialog checks, expiry, authenticated failure behavior and pass path. Discard the source before starting transfers and refresh on retry or context change. Avoid global cookie sharing. Compare database opens and setup latency with synthetic jars across parallel ranges, expired sessions and changed users. D4.1 addresses separate allocation costs in the same loop.

<a id="d33"></a>

## D3.3 · Avoid a second request when capture failure has no HTTP response

[Source step 66](../PLAN.md#step-66) · 3 systems · C2, C4, D3

In [`transfer_probe.rs:194`](../../crates/orbit-archive/src/backend/transfer_probe.rs#L194) transfer_validate_capture calls remote_download_banned after any non-cancelled failed range check. [`remote_probe.rs:433`](../../crates/orbit-archive/src/backend/remote_probe.rs#L433) page_banned makes another ranged fetch. This includes local setup failures and no-answer outcomes ([`transfer_probe.rs:109–169`](../../crates/orbit-archive/src/backend/transfer_probe.rs#L109)) where the first attempt supplied no page to classify.

Propagate an explicit failure category. Skip the diagnostic fetch for local initialization failures and transport failures before HTTP. Keep it for ambiguous provider responses and preserve cancellation and original errors. This removes an incidental second chance to detect a ban after transient failure. Count requests and compare messages for a failed setup, no answer, ban page and successful capture.

<details>
<summary>File inventory · 11 primary files</summary>

**`backend`**

[provider_network.h](../../backend/provider_network.h) · [transfer_http.h](../../backend/transfer_http.h) · [trust_store.c](../../backend/trust_store.c) · [trust_store.h](../../backend/trust_store.h)

**`crates/orbit-archive/src/backend`**

[content_range.rs](../../crates/orbit-archive/src/backend/content_range.rs) · [provider_network.rs](../../crates/orbit-archive/src/backend/provider_network.rs) · [retry_after.rs](../../crates/orbit-archive/src/backend/retry_after.rs) · [transfer_curl.rs](../../crates/orbit-archive/src/backend/transfer_curl.rs) · [transfer_http.rs](../../crates/orbit-archive/src/backend/transfer_http.rs) · [transfer_probe.rs](../../crates/orbit-archive/src/backend/transfer_probe.rs) · [transfer_validation.rs](../../crates/orbit-archive/src/backend/transfer_validation.rs)

</details>
