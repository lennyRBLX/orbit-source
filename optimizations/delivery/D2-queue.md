# D2 · Queue admission, links and bundles

[System index](../README.md) · [Plan](../PLAN.md) · [Host profile](../PROFILE.md)

Rust paths start at `crates/orbit-archive/src/backend/`. C paths start at repository root. Static review only.

<a id="d21"></a>

## D2.1 · Scan the queue once during bundle preflight

[Source step 05](../PLAN.md#step-05) · 1 system · D2

[`bundle.rs:568`](../../crates/orbit-archive/src/backend/bundle.rs#L568) prepare already checks aggregate space once, but each of up to 64 entries linearly searches the plan for duplicates and calls matching_jobs (99). With a valid drive and no matches, B entries visit B × J queue slots through two C accessors per slot.

Build a temporary set of reusable release IDs for this storage in one locked pass, excluding empty IDs, history removals and cancelled jobs. Use a separate seen set for input IDs. Skip indexing for one item. Keep the later live next_item check (285) because resumable cancellations and state changes matter there. Compare accessor counts, temporary bytes and required space for full bundles with duplicates, mixed storage and cancelled jobs.

<a id="d22"></a>

## D2.2 · Commit delivery options with new jobs

[Source step 51](../PLAN.md#step-51) · 2 systems · D2, R2

[`queue_admission.rs:503`](../../crates/orbit-archive/src/backend/queue_admission.rs#L503) create installs, saves and publishes a draft. For direct bundle creation, [`bundle.rs:325`](../../crates/orbit-archive/src/backend/bundle.rs#L325) next_item then calls add (234), sets auto-install and predecessor ([`backend/bundle_access.c:16`](../../backend/bundle_access.c#L16)) and saves again. Explicit stream or download overrides also save after creation ([`http_queue.rs:139`](../../crates/orbit-archive/src/backend/http_queue.rs#L139), [`links.rs:775`](../../crates/orbit-archive/src/backend/links.rs#L775), [`backend/transfer.c:330–340`](../../backend/transfer.c#L330)). The second save can fail after a default job is durable.

Pass optional install fields into new-job admission. Apply them after defaults but before the draft's single rollback-protected save. Trigger package scheduling and wake only on success. Retain separate updates for reused jobs, replacements and browser handoffs. Preserve dry runs and stream eligibility. Compare save counts and restored order/flags for direct bundles and pasted PKGs, including forced save failure. This is one caller-side change shared with R2. D1.2 covers post-admission TorBox work separately.

<details>
<summary>File inventory · 21 primary files</summary>

**`backend`**

[bundle.h](../../backend/bundle.h) · [bundle_access.c](../../backend/bundle_access.c) · [download_policy.h](../../backend/download_policy.h) · [history.h](../../backend/history.h) · [history_access.c](../../backend/history_access.c) · [link_storage_access.c](../../backend/link_storage_access.c) · [links.h](../../backend/links.h) · [queue.c](../../backend/queue.c) · [queue_link_access.c](../../backend/queue_link_access.c) · [queue_storage_access.c](../../backend/queue_storage_access.c)

**`crates/orbit-archive/src/backend`**

[bundle.rs](../../crates/orbit-archive/src/backend/bundle.rs) · [download_policy.rs](../../crates/orbit-archive/src/backend/download_policy.rs) · [history.rs](../../crates/orbit-archive/src/backend/history.rs) · [http_queue.rs](../../crates/orbit-archive/src/backend/http_queue.rs) · [link_drive.rs](../../crates/orbit-archive/src/backend/link_drive.rs) · [link_worker.rs](../../crates/orbit-archive/src/backend/link_worker.rs) · [links.rs](../../crates/orbit-archive/src/backend/links.rs) · [queue.rs](../../crates/orbit-archive/src/backend/queue.rs) · [queue_admission.rs](../../crates/orbit-archive/src/backend/queue_admission.rs) · [queue_link.rs](../../crates/orbit-archive/src/backend/queue_link.rs) · [queue_storage.rs](../../crates/orbit-archive/src/backend/queue_storage.rs)

</details>
