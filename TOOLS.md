# Tools

Command reference for project tools in `tools/`, `Makefile` and `deno.json`.

## Conventions

`path` · tags · purpose. H · runs on the host. C · touches a PS5 (owner consent). N · uses the network. Tests: [TESTS.md](TESTS.md).

## xtask

`tools/xtask/src/` · H / C / N · Build, embed, test, research and release.

| Cmd | Effect |
|---|---|
| `cargo xtask archive inspect --help` | Inspect bounded RAR or 7z metadata and report layout evidence. |
| `cargo xtask archive hints <report> --output <file> [--watch]` | Collect unverified filename claims from an inspection report. |
| `cargo xtask console trace <receiver> [--port <port>] [--launcher-imports-only]` | Build an instrumented startup ELF from `.deps/sdk-trace`. |
| `cargo xtask console send <elf> --host <ip> [--port <port>] --confirm-console-execution` | Send an ELF to a running PS5 loader. C |
| `cargo xtask console benchmark --host <ip> --confirm-console-execution [--extended\|--follow-up\|--long-confirm]` | Measure a running transfer benchmark. Records go to `.state/console-tests/`. C |
| `cargo xtask deps bootstrap` | Fetch pinned C deps (cJSON) into `.deps/`. N |
| `cargo xtask deps sqlite` | Fetch the SQLite amalgamation into `.deps/sqlite/`. N |
| `cargo xtask deps libraries <platform>` | Build one platform's native libraries. N |
| `cargo xtask embed assets\|ca\|launcher\|messages` | Write generated headers under `build/generated/`. |
| `cargo xtask web build` | Bundle the UI. |
| `cargo xtask web dev` | Serve the UI with watch rebuilds on the `config/network.json` port. |
| `cargo xtask web safari` | Open the host build in Safari. `SAFARI_PORT` overrides the port. |
| `cargo xtask build payload` | Build the PS5 payload. Needs Rust 1.100+ with rust-src. |
| `cargo xtask test <suite> [FILTER]` | Run a suite: `archives`, `library-replacement`, `links`, `reclaim`, `icons`, `catalog`. |
| `cargo xtask i18n extract\|check` | Extract UI strings, or check translations. |
| `cargo xtask research dlps --output <file> [--start-id <id> --end-id <id>\|--browser-captures <file>]` | Record unverified provider links from public DLPS index pages. N |
| `cargo xtask release check` | Check the release gates in `release-status.json`. |
| `cargo xtask release package [--review]` | Package the release. |

- Run from the checkout. `cargo xtask <group> --help` lists a group's commands.
- C commands need `--confirm-console-execution` and the owner's consent.
- `research` waits 3 s or more between pages and writes outside `catalog/`.

## make

`Makefile` · H / C · Native builds and test shortcuts.

| Cmd | Effect |
|---|---|
| `make host` | Build the desktop server `build/orbit-host`. |
| `make safari` | Build the host, then open it in Safari. |
| `make payload` | Build `build/orbit_store.elf`, carrying the saved runtime. |
| `make payload-core` | Build `build/orbit_core.elf` without the runtime. |
| `make trace-payload` | Build the instrumented trace ELF. |
| `make transfer-benchmark-ps5` | Build the benchmark ELF. Diagnostic only; never shipped. |
| `make test-archives` · `test-pspkg` · `test-links` · `test-icons` · `test-catalog` · `test-library-replacement` | Run that suite. `test-art` and `test-library` are aliases. |

- PS5 targets need the payload SDK from `tools/release-sources.json`.
- On macOS, Homebrew `llvm@19` and `openssl@3` are required.

## deno

`deno.json` · H · UI tasks.

| Cmd | Effect |
|---|---|
| `deno task dev` | Same as `cargo xtask web dev`. |
| `deno task build` | Type check, then bundle the UI. |
| `deno task typecheck` | Type check `src/`. |
| `deno task test` | Run xtask unit and frontend tests. |
| `deno task format` | Format with Biome. |
| `deno task build:icon` | Render the launcher icon PNG from its SVG. |
| `deno task i18n:extract` · `i18n:check` | Same as the `i18n` commands. |
| `deno task release:check` · `release:package` | Same as the `release` commands. |
| `deno task test:catalog` | Same as `cargo xtask test catalog`. |

## support files

`tools/` · H · Used by the builds above.

| File | Use |
|---|---|
| `tools/ps5-rustc` | rustc wrapper for PS5 builds; drops the `sevenz-rust2` cdylib. |
| `tools/native-tests/` | Native test drivers for `test catalog` and `test library-replacement`. |
| `tools/notification_messages.rs` | Generates notification text from `config/notification-messages.json`. |
| `tools/release-sources.json` | Pinned source archives with SHA-256 for release builds. |
