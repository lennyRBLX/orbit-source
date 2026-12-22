# T1 · Builds, assets and packaging

[System index](../README.md) · [Plan](../PLAN.md) · [Host profile](../PROFILE.md)

Paths start at orbit-source. Static inspection only. Counts describe code paths.

<a id="t12"></a>

## T1.2 · Bound memory during asset generation

[Source step 40](../PLAN.md#step-40) · 1 system · T1

[`tools/xtask/src/embed.rs:25–34,95–148`](../../tools/xtask/src/embed.rs#L25) (array, assets) keeps all decimal arrays in a String alongside the current original and compressed file. Each chosen byte adds one to three digits plus separators. dependencies::write ([`tools/xtask/src/dependencies.rs:6–22`](../../tools/xtask/src/dependencies.rs#L6)) then writes the entire header.

Factor the atomic writer into a callback over a buffered temporary file. Emit each array in sorted order as soon as the existing compression decision is made, retaining only table rows. Flush and propagate failures before persist, preserving permissions, exclusions and deterministic gzip. Compare header bytes and peak RSS on mixed large assets. Simulate an output error and check the old header survives.

<a id="t14"></a>

## T1.4 · Reuse staged checksums across manifests

[Source step 41](../PLAN.md#step-41) · 1 system · T1

[`tools/xtask/src/release.rs:80–88,134–155,283–296,334`](../../tools/xtask/src/release.rs#L80) (checksum, sums, package) streams each source file for SOURCE-SHA256SUMS then hashes all of them again for SHA256SUMS, including upstream archives. The ELF digest is also already available. cache_sources already verifies cached downloads.

Keep a digest map scoped to this private staging run, populated from the first staged-file pass and the validated ELF digest (also useful independently of T1.3). Preserve the final sorted enumeration, hashing new files and invalidating any rewritten path. Only reuse for files kept immutable during staging. Do not substitute upstream cache checks for staged copy verification. Compare bytes read and independently verify both manifests, including the ZIP and the source manifest itself.

<a id="t11"></a>

## T1.1 · Compile unchanged C units once

[Source step 42](../PLAN.md#step-42) · 1 system · T1

[`Makefile:13–16,24–25,94–110`](../../Makefile#L13) passes the complete C list to each host/test and runtime/store link. A store build needs the runtime first, so even in one clean build it compiles the same backend twice. Only [`backend/main.c:14,188`](../../backend/main.c#L14) tests ORBIT_EMBED_RUNTIME today. SQLite and Rust already have independent build products ([`Makefile:54–75`](../../Makefile#L54)).

Generate per-source objects and compiler dependency files, keyed by platform, toolchain and effective flags. Share runtime objects with store except main.o, retain the separate embedded image and strip steps, and keep host/test flags isolated. Guard against future uses of the macro in common units or headers by checking their dependency closure before sharing. Compare compiler invocations and elapsed time for clean, one-file and asset-only rebuilds. Verify both variants still link with the intended runtime symbols.

<a id="t13"></a>

## T1.3 · Stage the ELF while validating it

[Source step 60](../PLAN.md#step-60) · 2 systems · T1, T3

[`tools/xtask/src/release.rs:213–238,294–319`](../../tools/xtask/src/release.rs#L213) (package) retains the full ELF across dependency checks and source bundling to guarantee the written bytes match validation. Stream one open file into a private temporary file under build, counting bytes, updating SHA-256 and checking ELF magic and the terminated version marker with chunk overlap. Check timestamps on that handle and reject changes during copying. Move only the validated snapshot into the bundle after source ZIP creation. Keep the release lock and rollback. This trades earlier temporary disk use for bounded RAM. Verify boundary-spanning markers, wrong versions, concurrent path replacement, manifest size/digest and peak RSS.

<details>
<summary>File inventory · 19 primary files</summary>

**`.`**

[Makefile](../../Makefile) · [biome.json](../../biome.json) · [deno.json](../../deno.json) · [package.json](../../package.json) · [tsconfig.json](../../tsconfig.json)

**`.cargo`**

[config.toml](../../.cargo/config.toml)

**`crates/orbit-archive`**

[Cargo.toml](../../crates/orbit-archive/Cargo.toml) · [build.rs](../../crates/orbit-archive/build.rs)

**`tools`**

[notification_messages.rs](../../tools/notification_messages.rs) · [ps5-rustc](../../tools/ps5-rustc) · [release-sources.json](../../tools/release-sources.json)

**`tools/xtask`**

[Cargo.toml](../../tools/xtask/Cargo.toml)

**`tools/xtask/src`**

[dependencies.rs](../../tools/xtask/src/dependencies.rs) · [embed.rs](../../tools/xtask/src/embed.rs) · [i18n.rs](../../tools/xtask/src/i18n.rs) · [main.rs](../../tools/xtask/src/main.rs) · [native.rs](../../tools/xtask/src/native.rs) · [release.rs](../../tools/xtask/src/release.rs) · [web.rs](../../tools/xtask/src/web.rs)

</details>
