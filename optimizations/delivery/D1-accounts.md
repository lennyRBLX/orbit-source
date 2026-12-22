# D1 · Accounts, cookies and delivery policy

[System index](../README.md) · [Plan](../PLAN.md) · [Host profile](../PROFILE.md)

Paths start at `crates/orbit-archive/src/backend/`. Static observations. Proposed checks are offline.

<a id="d11"></a>

## D1.1 · Reuse TorBox account pages without locking through network calls

[Source step 12](../PLAN.md#step-12) · 1 system · D1

In [`debrid_resolve.rs:191`](../../crates/orbit-archive/src/backend/debrid_resolve.rs#L191) plan_auto skips known sizes. On an unknown covered route, [`debrid_web.rs:286`](../../crates/orbit-archive/src/backend/debrid_web.rs#L286) metadata tries the hash first. On eligible misses, Lookup::account_size (249–283) holds CACHE through page zero refresh, every detail request and every subsequent page. Only page zero survives. Two misses scanning the same full account repeat every later offset and one can delay an unrelated first-page hit.

Keep immutable summaries by account revision and offset under the existing expiry, with a byte cap and eviction. Elect one fetcher per missing page, release the mutex for I/O and detail checks, wake waiters on failure and discard stale generations. Preserve raw page counts, URL and file checks, cancellation and backoff. Bound simultaneous requests so releasing the mutex cannot flood the account. Leave fresh job resolution separate ([`debrid_resolve.rs:420`](../../crates/orbit-archive/src/backend/debrid_resolve.rs#L420) Query::page). Replay overlapping multi-page lookups, a changed key and a throttle. Count requests per offset, lock wait and retained bytes.

<a id="d12"></a>

## D1.2 · Schedule background creates on one worker

[Source step 52](../PLAN.md#step-52) · 2 systems · D1, D2

[`http_queue.rs:155`](../../crates/orbit-archive/src/backend/http_queue.rs#L155) calls AutoPlan::request_cache after successful admission. [`debrid_resolve.rs:177,227`](../../crates/orbit-archive/src/backend/debrid_resolve.rs#L177) spawns a thread per eligible direct download, retaining its boxed route and potentially sleeping for a shared create slot. CREATE_INTERVAL is 61 seconds (30). Each wake rechecks the same clock. The 180-second guard checks each wait separately.

Use a bounded, wakeable queue for these optional requests. Coalesce pending entries by account revision and canonical URL, expire by absolute deadline, revalidate coverage and key at dispatch and stop with the account worker. Preserve foreground reservations (reserve_submission, 600), Retry-After and immediate direct downloads. Drop optional work on overflow and never merge durable jobs. With a fake clock, compare thread count, pending bytes and calls for repeated routes, foreground contention, key replacement and shutdown.

<details>
<summary>File inventory · 18 primary files</summary>

**`backend`**

[archive_account.h](../../backend/archive_account.h) · [debrid.c](../../backend/debrid.c) · [debrid.h](../../backend/debrid.h) · [debrid_account.h](../../backend/debrid_account.h) · [viking_pass.h](../../backend/viking_pass.h) · [viking_session.h](../../backend/viking_session.h)

**`crates/orbit-archive/src/backend`**

[archive_account.rs](../../crates/orbit-archive/src/backend/archive_account.rs) · [debrid_account.rs](../../crates/orbit-archive/src/backend/debrid_account.rs) · [debrid_reply.rs](../../crates/orbit-archive/src/backend/debrid_reply.rs) · [debrid_resolve.rs](../../crates/orbit-archive/src/backend/debrid_resolve.rs) · [debrid_transport.rs](../../crates/orbit-archive/src/backend/debrid_transport.rs) · [debrid_web.rs](../../crates/orbit-archive/src/backend/debrid_web.rs) · [viking_cookies.rs](../../crates/orbit-archive/src/backend/viking_cookies.rs) · [viking_pass.rs](../../crates/orbit-archive/src/backend/viking_pass.rs) · [viking_session.rs](../../crates/orbit-archive/src/backend/viking_session.rs)

**`src`**

[ArchiveAccount.tsx](../../src/ArchiveAccount.tsx) · [Debrid.tsx](../../src/Debrid.tsx) · [VikingAccount.tsx](../../src/VikingAccount.tsx)

</details>
