# S4 · Installation, streaming and receipts

[System index](../README.md) · [Plan](../PLAN.md) · [Host profile](../PROFILE.md)

Static audit of orbit-source. Bare Rust filenames are relative to `crates/orbit-archive/src/backend/`. Other paths start at the repository root. Validation below is proposed.

<a id="s41"></a>

## S4.1 · Narrow the active install poll snapshot

[Source step 19](../PLAN.md#step-19) · 1 system · S4

[`package_installation.rs:245–260,394–417`](../../crates/orbit-archive/src/backend/package_installation.rs#L245) `Selection::snapshot/worker` deep-copies the selected receipt under lock ([`package_receipts.rs:137`](../../crates/orbit-archive/src/backend/package_receipts.rs#L137)) then searches its copied package list by ID on every poll. [`package_worker.rs:179–263`](../../crates/orbit-archive/src/backend/package_worker.rs#L179) `Installer::poll` usually needs a job ID, source identity and a few flags.

Add a typed poll work item with owned identifiers, source and job fields. Retain complete snapshots for reclaim recovery. On completion reacquire and validate the same live job before obtaining cleanup and notification data, releasing the lock before I/O. Keep one installation slot and the pre-submit checkpoint ([`package_worker.rs:267–281`](../../crates/orbit-archive/src/backend/package_worker.rs#L267)). Compare copied bytes and lock duration with many sibling packages. Check stale jobs, failed polls, restart and changed-source cleanup. Progress counters already avoid durable writes by themselves (45–74).

<a id="s42"></a>

## S4.2 · Recycle evicted streaming buffers

[Source step 20](../PLAN.md#step-20) · 1 system · S4

[`package_stream.rs:405–424`](../../crates/orbit-archive/src/backend/package_stream.rs#L405) `Window::complete` moves completed data to the pool and allocates storage for the next block in a run. `Pool::want` (819–850) drops the evicted vector and builds a temporary ages vector under lock. Grid sharing and contiguous requests already exist (662–779, 1182–1258).

Return cleared evicted vectors to a bounded installation-local spare list. Take a suitable spare when starting the next block, charging spare capacity against the existing memory budget. Select eviction victims directly from block metadata with the same ordering. Never recycle pending or referenced bytes, trim at teardown and retain short-tail handling. Compare allocation counts, peak capacity, time waiting on the pool mutex and request counts in the stream pool and read-ahead fixtures. Verify identical reads across eviction, retries and cancellation.

<a id="s43"></a>

## S4.3 · Run history pruning on relevant changes

[Source step 55](../PLAN.md#step-55) · 2 systems · D2, S4

[`package_installation.rs:394–401`](../../crates/orbit-archive/src/backend/package_installation.rs#L394) `worker` invokes [`package_receipts.rs:422`](../../crates/orbit-archive/src/backend/package_receipts.rs#L422) `prune_history` every iteration, including unchanged progress polls. It holds Orbit and package locks while traversing receipts and calling job_find for queue origins before checking settlement. The rollback copy already waits for an actual deletion.

Track queue membership and receipt eligibility generations. Skip the traversal when both match the last successful prune. Start dirty on restore, account for streaming, removal, chain and terminal state changes, and retry after copy or persistence failure. Preserve lock order and rollback. Compare visits and job_find calls during unchanged polls. Verify pruning when a job disappears before or after settlement. Coordinate queue membership invalidation with D2.

<a id="s44"></a>

## S4.4 · Reuse worker-local ShadowMount connections

[Source step 68](../PLAN.md#step-68) · 4 systems · D3, R4, S2, S4

[`package_platform.rs:112–125,240–252`](../../crates/orbit-archive/src/backend/package_platform.rs#L112) `request/package_platform_poll` repeatedly posts status. [`library_worker.rs:198–199,260–280`](../../crates/orbit-archive/src/backend/library_worker.rs#L198) `inventory` requests version followed by games when supported. Both routes reach [`shadowmount_transport.rs:194–221`](../../crates/orbit-archive/src/backend/shadowmount_transport.rs#L194) `shadowmount_request`, which creates a fresh Easy. [`transfer_curl.rs:926–989`](../../crates/orbit-archive/src/backend/transfer_curl.rs#L926) `loopback_post` resets options and intentionally isolates loopback from shared pools. The streaming path already reuses its own connection ([`package_stream.rs:186`](../../crates/orbit-archive/src/backend/package_stream.rs#L186), [`package_ws.rs:4–12`](../../crates/orbit-archive/src/backend/package_ws.rs#L4)).

Use shadowmount_request_with_handle ([`shadowmount_transport.rs:153`](../../crates/orbit-archive/src/backend/shadowmount_transport.rs#L153)) with a dedicated handle per serial worker and port for these reads. Reset options after each call, retire on endpoint change or shutdown and retain timeout, cancellation and response caps. Keep submissions separate and never replay them. No public pool, shared concurrent handle or additional tunnel is needed. Compare accepted sockets versus HTTP requests with a loopback fixture supporting keep-alive, then forced close and port changes. Benefits depend on server persistence. Request count should remain unchanged. Coordinate this once with D3 and S2.

Related S1.2 covers the separate per-file receipt lock scan.

<details>
<summary>File inventory · 19 primary files</summary>

**`backend`**

[packages.c](../../backend/packages.c) · [packages.h](../../backend/packages.h)

**`crates/orbit-archive/src/backend`**

[package_actions.rs](../../crates/orbit-archive/src/backend/package_actions.rs) · [package_files.rs](../../crates/orbit-archive/src/backend/package_files.rs) · [package_installation.rs](../../crates/orbit-archive/src/backend/package_installation.rs) · [package_platform.rs](../../crates/orbit-archive/src/backend/package_platform.rs) · [package_receipts.rs](../../crates/orbit-archive/src/backend/package_receipts.rs) · [package_reclaim.rs](../../crates/orbit-archive/src/backend/package_reclaim.rs) · [package_reclaim_install.rs](../../crates/orbit-archive/src/backend/package_reclaim_install.rs) · [package_removal.rs](../../crates/orbit-archive/src/backend/package_removal.rs) · [package_scan.rs](../../crates/orbit-archive/src/backend/package_scan.rs) · [package_stream.rs](../../crates/orbit-archive/src/backend/package_stream.rs) · [package_tree.rs](../../crates/orbit-archive/src/backend/package_tree.rs) · [package_worker.rs](../../crates/orbit-archive/src/backend/package_worker.rs) · [package_ws.rs](../../crates/orbit-archive/src/backend/package_ws.rs) · [shadowmount_config.rs](../../crates/orbit-archive/src/backend/shadowmount_config.rs) · [shadowmount_transport.rs](../../crates/orbit-archive/src/backend/shadowmount_transport.rs)

**`src`**

[Installation.tsx](../../src/Installation.tsx) · [PackageSetting.tsx](../../src/PackageSetting.tsx)

</details>
