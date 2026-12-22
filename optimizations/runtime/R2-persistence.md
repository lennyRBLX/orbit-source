# R2 · Persistent state and favorites

[System index](../README.md) · [Plan](../PLAN.md) · [Host profile](../PROFILE.md)

Paths relative to `crates/orbit-archive/src/backend/`.

<a id="r21"></a>

## R2.1 · Skip printing superseded durable saves

[Source step 21](../PLAN.md#step-21) · 1 system · R2

[`state_snapshot.rs:26–50,85–95`](../../crates/orbit-archive/src/backend/state_snapshot.rs#L26) captures a cJSON tree and Snapshot::write materializes a second, contiguous copy. Only then does [`state_file.rs:17–35`](../../crates/orbit-archive/src/backend/state_file.rs#L17) (Generations::write) reject generations already durable. Out-of-order snapshots therefore avoid disk work but can still allocate and print every job from [`state_codec.rs:384–410`](../../crates/orbit-archive/src/backend/state_codec.rs#L384).

Publish the durable watermark after successful directory sync and check it before printing. Use a nonblocking read of the existing generation lock or a monotonic atomic mirror scoped to the same state directory. Drop skipped documents normally and retain the writer's authoritative check for races. Never skip on capture, rename or reported outcome alone. Exercise reverse completion, newer write failure and failed directory sync followed by retry. Compare print counts, allocated bytes and restored state. Benefit depends on actual overlap.

<a id="r22"></a>

## R2.2 · Deduplicate restored favorites in one pass

[Source step 22](../PLAN.md#step-22) · 1 system · R2

[`state_restore.rs:677–681`](../../crates/orbit-archive/src/backend/state_restore.rs#L677) feeds each valid ID to [`favorites.rs:50,84–94`](../../crates/orbit-archive/src/backend/favorites.rs#L50) (orbit_state_add_favorite), scanning the growing list each time. Distinct entries incur a triangular number of comparisons. During restore only, build a capacity-bounded set of borrowed ID bytes and append first occurrences directly through a bulk helper. Seed from any preexisting rows, retain input order, capacity and length checks, and drop the set before releasing JSON. Keep single-edit lookup simple. Compare restore time and temporary memory for small and full lists with duplicates, invalid lengths and overflow. Retain the scan if realistic lists are too short to repay allocation.

Related work appears once in R1.2. Favorites revision changes must include [`favorites.rs:97–112`](../../crates/orbit-archive/src/backend/favorites.rs#L97) reconciliation and exclude no-op or rolled-back edits at [`favorites.rs:140–164`](../../crates/orbit-archive/src/backend/favorites.rs#L140).

<details>
<summary>File inventory · 14 primary files</summary>

**`backend`**

[state.c](../../backend/state.c) · [state_access.c](../../backend/state_access.c) · [state_codec.h](../../backend/state_codec.h) · [state_file.h](../../backend/state_file.h) · [state_job_fields.h](../../backend/state_job_fields.h)

**`crates/orbit-archive/src/backend`**

[favorites.rs](../../crates/orbit-archive/src/backend/favorites.rs) · [http_favorites.rs](../../crates/orbit-archive/src/backend/http_favorites.rs) · [json.rs](../../crates/orbit-archive/src/backend/json.rs) · [private_state.rs](../../crates/orbit-archive/src/backend/private_state.rs) · [state_codec.rs](../../crates/orbit-archive/src/backend/state_codec.rs) · [state_file.rs](../../crates/orbit-archive/src/backend/state_file.rs) · [state_lock.rs](../../crates/orbit-archive/src/backend/state_lock.rs) · [state_restore.rs](../../crates/orbit-archive/src/backend/state_restore.rs) · [state_snapshot.rs](../../crates/orbit-archive/src/backend/state_snapshot.rs)

</details>
