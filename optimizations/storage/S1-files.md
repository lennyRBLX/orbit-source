# S1 · File browsing, drives and space

[System index](../README.md) · [Plan](../PLAN.md) · [Host profile](../PROFILE.md)

Static audit of orbit-source. Bare Rust filenames are relative to `crates/orbit-archive/src/backend/`. Other paths start at the repository root. Validation below is proposed.

<a id="s11"></a>

## S1.1 · Keep folder order through progress updates

[Source step 16](../PLAN.md#step-16) · 1 system · S1

In [`src/useFiles.ts:86–111,147–158`](../../src/useFiles.ts#L86), useFiles already prevents overlapping status requests, but updating operation state repeats filtering and numeric locale sorting on every render. Even a completed measure can request the whole directory again at line 95 while lines 96–100 already store its size.

Memoize rows by listing, normalized query and sort. Reuse an Intl.Collator matching the current options. Skip the terminal reload for measure when no listing metadata can change, keeping explicit refresh and reloads after mutations or partial failures. Compare sort counts and /files/list calls during measurement, check numeric names, missing sizes and folder navigation.

<a id="s12"></a>

## S1.2 · Collect installer locks once per directory

[Source step 53](../PLAN.md#step-53) · 2 systems · S1, S4

[`files_view.rs:216–275`](../../crates/orbit-archive/src/backend/files_view.rs#L216) `list` collects guards once, yet [`files_guards.rs:97`](../../crates/orbit-archive/src/backend/files_guards.rs#L97) `Guards::locked` calls [`package_removal.rs:46`](../../crates/orbit-archive/src/backend/package_removal.rs#L46) `packages_path_busy` for each eligible row. Each call locks receipts and can walk all packages, rebuilding in-flight paths. Even idle history costs repeated scans.

Expose one listing-only snapshot of in-flight paths under the package lock. Match with the same directional below predicate, path capacity and reason precedence after release. Keep live checks for actions. Compare package lock entries and receipt visits per listing with idle history and active installs. Check parent paths, sibling prefixes and a state change before rename.

<a id="s13"></a>

## S1.3 · Read guarded game paths directly

[Source step 54](../PLAN.md#step-54) · 2 systems · S1, S2

[`files_guards.rs:73`](../../crates/orbit-archive/src/backend/files_guards.rs#L73) `Guards::library` needs only installed or mounted paths. [`library_view.rs:201–293`](../../crates/orbit-archive/src/backend/library_view.rs#L201) `snapshot` duplicates games, capabilities, action and job data, then takes a replacement snapshot too.

Add a library helper that preserves request_if_due and copies only qualifying paths while holding LibraryLock after releasing the queue lock. Preserve stale inventory semantics and avoid treating allocation failure as permission. Compare allocated bytes and library lock time per listing, verifying identical reasons through refresh and unmount. This removes an internal consumer independently of S2 changes to public polling.

<details>
<summary>File inventory · 28 primary files</summary>

**`backend`**

[fd_io.h](../../backend/fd_io.h) · [files.c](../../backend/files.c) · [files.h](../../backend/files.h) · [files_tree.h](../../backend/files_tree.h) · [ps5_fs.c](../../backend/ps5_fs.c) · [space.h](../../backend/space.h) · [space_access.c](../../backend/space_access.c) · [storage_access.c](../../backend/storage_access.c)

**`crates/orbit-archive/src/backend`**

[files_admission.rs](../../crates/orbit-archive/src/backend/files_admission.rs) · [files_guards.rs](../../crates/orbit-archive/src/backend/files_guards.rs) · [files_progress.rs](../../crates/orbit-archive/src/backend/files_progress.rs) · [files_removal.rs](../../crates/orbit-archive/src/backend/files_removal.rs) · [files_reservation.rs](../../crates/orbit-archive/src/backend/files_reservation.rs) · [files_tree.rs](../../crates/orbit-archive/src/backend/files_tree.rs) · [files_view.rs](../../crates/orbit-archive/src/backend/files_view.rs) · [files_worker.rs](../../crates/orbit-archive/src/backend/files_worker.rs) · [fs.rs](../../crates/orbit-archive/src/backend/fs.rs) · [http_files.rs](../../crates/orbit-archive/src/backend/http_files.rs) · [ps5_fs.rs](../../crates/orbit-archive/src/backend/ps5_fs.rs) · [space.rs](../../crates/orbit-archive/src/backend/space.rs) · [storage.rs](../../crates/orbit-archive/src/backend/storage.rs)

**`src`**

[DefaultDrive.tsx](../../src/DefaultDrive.tsx) · [FileActions.tsx](../../src/FileActions.tsx) · [Files.tsx](../../src/Files.tsx) · [FreeSpace.tsx](../../src/FreeSpace.tsx) · [useFiles.ts](../../src/useFiles.ts)

**`src/interfaces`**

[CrossbarFiles.tsx](../../src/interfaces/CrossbarFiles.tsx) · [PanoramaFiles.tsx](../../src/interfaces/PanoramaFiles.tsx)

</details>
