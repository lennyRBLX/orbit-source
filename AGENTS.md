# Agents

Read [TOOLS.md](TOOLS.md) before you build, run or package.

## Tests

Read [TESTS.md](TESTS.md) before you touch tests. Pick tests by its When column.

### Write

- Test Downloading, Metadata, Caching or Installing only.
- Cover success and failure.
- Act like a user or the console: real inputs, temp-dir fixtures.
- Stay fast: no network, no sleeps.
- Same work as an existing test? Add a commented block to it.
- Skip tests the compiler already covers: sizes, constants, plain mappings.
- Add or edit the test's TESTS.md row in the same change.

### Run

| Cmd | Runs |
|---|---|
| `make test-archives` | Archive crate tests. |
| `make test-pspkg` | PSPKG parsing tests. |
| `deno task test` | xtask unit and frontend tests. Needs Deno. |
| `cargo test --manifest-path tools/xtask/Cargo.toml --test browse_browser -- --ignored --test-threads=1` | Firefox UI tests. |
| `cargo xtask test catalog [FILTER]` | Catalog suite. `--list` names cases. |
| `cargo xtask test links` | Link download and install, end to end. |
| `cargo xtask test icons` | Artwork, end to end. |
| `ORBIT_RECLAIM_VOLUME=<small volume> cargo xtask test reclaim` | Space freeing on a real drive. |
| `cargo xtask test library-replacement` | Game replacement. |

- Run the narrowest suite for your change first, then its neighbours.
- Run Firefox tests one at a time; parallel runs fight over the browser.
