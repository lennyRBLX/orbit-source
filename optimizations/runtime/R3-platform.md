# R3 · Startup, launcher and power

[System index](../README.md) · [Plan](../PLAN.md) · [Host profile](../PROFILE.md)

Paths relative to `crates/orbit-archive/src/backend/`.

<a id="r32"></a>

## R3.2 · Gate background checks before constructing status JSON

[Source step 03](../PLAN.md#step-03) · 1 system · R3

[`service.rs:416–426`](../../crates/orbit-archive/src/backend/service.rs#L416) calls power_tick after each one-second sleep. On supported, running systems [`power.rs:552–563`](../../crates/orbit-archive/src/backend/power.rs#L552) probes work before tick_locked checks whether shutdown is enabled ([`power.rs:494–502`](../../crates/orbit-archive/src/backend/power.rs#L494)). Even when links or space are busy, background_busy builds and discards four JSON trees ([`power.rs:471–491`](../../crates/orbit-archive/src/backend/power.rs#L471)).

After keep-awake, check the preference under OrbitLock and return if disabled. Release it before probing, retain the epoch and final locked recheck, and short-circuit on the first busy result after separating any required housekeeping from status calls. A newly enabled schedule can wait until the next tick. Count status calls and tick CPU with shutdown disabled, with active links and during countdown. Verify failure cancellation, request races and keep-awake.

<a id="r31"></a>

## R3.1 · Skip the saved image on Payload Manager disable

[Source step 34](../PLAN.md#step-34) · 1 system · R3

[`autoboot.rs:363–409`](../../crates/orbit-archive/src/backend/autoboot.rs#L363) (set_startup) calls saved before dispatch. This reads the whole bounded ELF into a Vec at [`autoboot.rs:212–220`](../../crates/orbit-archive/src/backend/autoboot.rs#L212), even though set_payload_startup(false, …) only edits the list. Dispatch that case under the existing lock with no image before loading it. Preserve manager checks, locking and missing-image errors on enable. Autoload disable still needs same_content before removing a matching copy ([`autoboot.rs:430`](../../crates/orbit-archive/src/backend/autoboot.rs#L430)). Existing ensure_copy already avoids identical writes ([`autoboot_files.rs:134`](../../crates/orbit-archive/src/backend/autoboot_files.rs#L134)). Compare image bytes read and peak allocation for disable with large, absent and invalid saved files, verifying unrelated entries and copies remain untouched.

<a id="r33"></a>

## R3.3 · Query shutdown blockers directly

[Source step 69](../PLAN.md#step-69) · 5 systems · C4, R3, R4, S1, S4

For the remaining enabled ticks, replace the four producers in [`power.rs:449–491`](../../crates/orbit-archive/src/backend/power.rs#L449) with read-only predicates under each owner's lock. Reuse the same state classifications as their UI projections, including checking, pending mounts, unconfirmed installs and file errors. Do not substitute transfers_active, which checks a different set ([`power.rs:541–549`](../../crates/orbit-archive/src/backend/power.rs#L541)). Treat unknown status as busy. Keep lock acquisition outside OrbitLock and avoid nesting owner locks. Compare predicates against existing replies across transitional states and measure allocations per enabled tick **after** R3.2. Count one shared change across these owners.

<details>
<summary>File inventory · 23 primary files</summary>

**`backend`**

[autoboot.c](../../backend/autoboot.c) · [firmware.h](../../backend/firmware.h) · [main.c](../../backend/main.c) · [power.c](../../backend/power.c) · [power.h](../../backend/power.h) · [process_identity.c](../../backend/process_identity.c) · [process_identity.h](../../backend/process_identity.h) · [ps5_rust.c](../../backend/ps5_rust.c)

**`crates/orbit-archive/src/backend`**

[autoboot.rs](../../crates/orbit-archive/src/backend/autoboot.rs) · [autoboot_files.rs](../../crates/orbit-archive/src/backend/autoboot_files.rs) · [boot.rs](../../crates/orbit-archive/src/backend/boot.rs) · [firmware.rs](../../crates/orbit-archive/src/backend/firmware.rs) · [power.rs](../../crates/orbit-archive/src/backend/power.rs) · [process_identity.rs](../../crates/orbit-archive/src/backend/process_identity.rs)

**`crates/orbit-archive/src/backend/launcher`**

[mod.rs](../../crates/orbit-archive/src/backend/launcher/mod.rs) · [platform.rs](../../crates/orbit-archive/src/backend/launcher/platform.rs) · [ps5.rs](../../crates/orbit-archive/src/backend/launcher/ps5.rs)

**`launcher`**

[install.h](../../launcher/install.h)

**`launcher/sce_sys`**

[param.json](../../launcher/sce_sys/param.json)

**`src`**

[AutoStart.tsx](../../src/AutoStart.tsx) · [PowerSetting.tsx](../../src/PowerSetting.tsx) · [firmware.ts](../../src/firmware.ts) · [restartVerification.ts](../../src/restartVerification.ts)

</details>
