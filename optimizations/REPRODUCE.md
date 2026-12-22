# Reproducing the host measurements

[Runtime results](PROFILE.md) · [Publisher results](../../orbit-store-ps5/optimizations/PROFILE.md)

These optional snippets reproduce the local profiles from sibling checkouts. They import only the schema, wire reader and pure UI functions. They never start Orbit. Use a temporary directory outside the repositories, keep the same target between passes and do not point any process at a console. The host needs Rust 1.100, Deno, Python 3 and cached Cargo dependencies. Initial dependency setup fetched registry packages. The steps below stay offline. The sample counts correspond to the pinned publication.

## Prepare the driver

From the root of `orbit-source` on macOS, run in one shell.

```sh
SOURCE="$PWD"
STORE="$(cd ../orbit-store-ps5 && pwd)"
WORK="$(mktemp -d)"
cd "$WORK"
mkdir src
mkdir source store
git -C "$SOURCE" archive b1ffdff crates/orbit-archive/src/catalog_wire.rs crates/orbit-archive/Cargo.lock src | tar -xf - -C source
git -C "$STORE" archive 1f16960 tools/catalog_packager/src/schema.rs data | tar -xf - -C store
cp source/crates/orbit-archive/Cargo.lock Cargo.lock
export CARGO_NET_OFFLINE=true CARGO_TARGET_DIR="$WORK/target"
cat > Cargo.toml <<'END'
[package]
name="orbit-audit-local"
version="0.0.0"
edition="2024"
[dependencies]
flate2="=1.1.11"
prost="=0.14.6"
sha2="=0.11.2"
libc="=0.2.191"
END
```

Save the following as `$WORK/src/main.rs`. The original run used absolute paths. These paths resolve inside the exported snapshots. The timing helper measures process CPU and elapsed time separately.


```rust
#![allow(dead_code)]
#[path = "../store/tools/catalog_packager/src/schema.rs"]
mod schema;
#[path = "../source/crates/orbit-archive/src/catalog_wire.rs"]
mod wire;
use prost::Message;
use schema::*;
use std::{fs, hint::black_box, io::Write, time::Instant};
fn cpu() -> f64 {
    let mut t = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    assert_eq!(
        unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut t) },
        0
    );
    1e3 * t.tv_sec as f64 + 1e-6 * t.tv_nsec as f64
}
fn measure<T>(name: &str, n: usize, mut f: impl FnMut() -> T) {
    drop(black_box(f()));
    let mut ms = Vec::new();
    let mut times = Vec::new();
    for _ in 0..n {
        let t = Instant::now();
        let start = cpu();
        let x = black_box(f());
        times.push(cpu() - start);
        ms.push(t.elapsed().as_secs_f64() * 1e3);
        drop(x);
    }
    ms.sort_by(f64::total_cmp);
    times.sort_by(f64::total_cmp);
    print!("CPU {:.3} ", times[n / 2]);
    println!(
        "{} n={} median={:.3} ms min={:.3} max={:.3}",
        name,
        n,
        ms[n / 2],
        ms[0],
        ms[n - 1]
    );
}
fn gzip(v: &[u8]) -> Vec<u8> {
    let mut enc = flate2::GzBuilder::new()
        .mtime(0)
        .write(Vec::new(), flate2::Compression::best());
    enc.write_all(v).unwrap();
    enc.finish().unwrap()
}
fn publish<T: Message + Default + PartialEq>(raw: &[u8], gz: &[u8]) {
    let obj = T::decode(raw).unwrap();
    let enc = obj.encode_to_vec();
    let compressed = gzip(&enc);
    println!(
        "re-encoded bytes={}, matches_wire={} matches_gzip={}",
        compressed.len(),
        enc == raw,
        compressed == gz
    );
    measure("prost decode", 9, || T::decode(raw).unwrap());
    measure("prost encode", 9, || obj.encode_to_vec());
    measure("gzip best", 5, || gzip(&enc));
}
fn main() {
    let task = std::env::args().nth(1).unwrap();
    if task == "counts" {
        package_counts();
        return;
    }
    for (i, name) in wire::PART_NAMES.iter().enumerate() {
        let gz = fs::read(format!("store/data/{name}")).unwrap();
        let len = wire::inflated_size(&gz, wire::PART_LIMITS[i]).unwrap();
        let mut raw = vec![0; len];
        wire::inflate(&gz, &mut raw).unwrap();
        let mut cur = &raw[..];
        let (1, wire::Value::Bytes(h)) = wire::field(&mut cur).unwrap() else {
            panic!()
        };
        let h = PackageHeader::decode(h).unwrap();
        let header = wire::Header {
            revision: h.packaged_at_unix_seconds.try_into().unwrap(),
            probes: h.metadata_probe_count,
            source_hash: &h.source_manifest_sha256,
        };
        let count = [6296, 4116, 1723, 281][i];
        println!(
            "{name} gz={} raw={} rows={} sha={:x?}",
            gz.len(),
            len,
            count,
            wire::digest(&gz)
        );
        if task == "wire" {
            measure("digest", 15, || wire::digest(&gz));
            measure("inflate", 15, || wire::inflate(&gz, &mut raw).unwrap());
            measure("visit", 15, || {
                wire::visit_package(&raw, &header, count, |row| {
                    black_box(row);
                    true
                })
                .unwrap()
            });
        } else if task == "publish" {
            match i {
                0 => publish::<GamesPackage>(&raw, &gz),
                1 => publish::<ReleaseLocationsPackage>(&raw, &gz),
                2 => publish::<AddonsPackage>(&raw, &gz),
                _ => publish::<FranchisesPackage>(&raw, &gz),
            }
        } else if task == "fixture" && i == 0 {
            let mut out = fs::File::create("games.tsv").unwrap();
            for g in GamesPackage::decode(&raw[..]).unwrap().games {
                writeln!(
                    out,
                    "{}\t{}\t{}\t{}\t{}",
                    g.orbit_id,
                    g.title.replace(['\t', '\r', '\n'], " "),
                    g.release_date,
                    g.playstation_title_ids.join(","),
                    g.release_regions.join(",")
                )
                .unwrap();
            }
        } else if task == "fixture" && i == 1 {
            use std::collections::HashSet;
            let p = ReleaseLocationsPackage::decode(&raw[..]).unwrap();
            let links: Vec<_> = p
                .groups
                .iter()
                .flat_map(|g| g.download_links.iter().map(|l| &l.link))
                .collect();
            println!(
                "links={} distinct={} max_group={}",
                links.len(),
                links.iter().copied().collect::<HashSet<_>>().len(),
                p.groups
                    .iter()
                    .map(|g| g.download_links.len())
                    .max()
                    .unwrap()
            );
        }
    }
}
fn package_counts() {
    let read = |i: usize| {
        let z = fs::read(format!("store/data/{}", wire::PART_NAMES[i])).unwrap();
        let mut r = vec![0; wire::inflated_size(&z, wire::PART_LIMITS[i]).unwrap()];
        wire::inflate(&z, &mut r).unwrap();
        r
    };
    let games = GamesPackage::decode(&read(0)[..]).unwrap().games;
    let releases = ReleaseLocationsPackage::decode(&read(1)[..]).unwrap();
    let addons = AddonsPackage::decode(&read(2)[..]).unwrap();
    println!(
        "release_header={:?}, addon_header={:?}",
        releases.header, addons.header
    );
    for xs in [
        releases
            .groups
            .iter()
            .map(|x| x.package_index.as_ref().unwrap())
            .collect::<Vec<_>>(),
        addons
            .groups
            .iter()
            .map(|x| x.package_index.as_ref().unwrap())
            .collect::<Vec<_>>(),
    ] {
        let (mut by_index, mut visits, mut compared, mut misses) = (0u64, 0u64, 0u64, 0u64);
        for key in &xs {
            if key.kind == 2 {
                continue;
            }
            by_index += 1;
            if !games.iter().any(|g| {
                visits += 1;
                g.playstation_package_indices.iter().any(|p| {
                    compared += 1;
                    p.index_id == key.index_id && p.platform == key.platform
                })
            }) {
                misses += 1
            }
        }
        println!(
            "input={} by_index={by_index}, game visits={visits}, index comparisons={compared}, misses={misses}",
            xs.len()
        );
    }
}

```

## Run the isolated operations

```sh
cargo build --release --offline
BIN="$WORK/target/release/orbit-audit-local"
"$BIN" fixture
"$BIN" counts
/usr/bin/time -l "$BIN" wire
/usr/bin/time -l "$BIN" publish
```

`fixture` writes only the five-column game input beside the driver. The release URL count stays in memory. To check the four archives against the manifest separately, run the following from the same directory.

```sh
python3 - <<'PYTHON'
import hashlib, json, pathlib
data = pathlib.Path("store/data")
files = json.loads((data / "manifest.json").read_bytes())["files"]
for name, expected in files.items():
    part = (data / name).read_bytes()
    assert len(part) == expected["bytes"]
    assert hashlib.sha256(part).hexdigest() == expected["sha256"]
PYTHON
```

## UI measurements

Save as `$WORK/ui.ts`. The output columns are median process CPU, median elapsed, minimum elapsed and maximum elapsed in milliseconds. The first elapsed-only run omitted the CPU samples. Run `/usr/bin/time -l deno run --no-config --no-lock --no-npm --cached-only --allow-read=games.tsv --unstable-sloppy-imports ui.ts`.

```ts
import {
  groupBrowseGames,
  groupGames,
} from "./source/src/catalog/categorize.ts";
import {
  browseGames,
  choiceCounts,
  defaultFilters,
  discoverRows,
  regionChoices,
  searchGames,
} from "./source/src/catalog/qualify.ts";
import { shareSnapshot } from "./source/src/snapshot.ts";
const rows = Deno.readTextFileSync("games.tsv").trimEnd().split("\n").map(
  (line, i) => {
    const [gameId, title, releaseDate, ids, regions] = line.split("\t");
    const titleIds = ids ? ids.split(",") : [];
    return {
      gameId,
      title,
      releaseDate,
      titleId: titleIds[0] || "",
      titleIds,
      releaseRegions: regions ? regions.split(",") : [],
      id: "g" + i,
      catalogueOnly: true,
      downloadCount: 1,
      sizeBytes: 0,
    };
  },
);
const games = groupGames(rows), cards = groupBrowseGames(games).games;
let sink;
function measure(name, f, n = 21) {
  for (let i = 0; i < 3; i++) sink = f();
  let times = [], costs = [];
  for (let i = 0; i < n; i++) {
    let start = performance.now();
    const before = Deno.cpuUsage();
    sink = f();
    const after = Deno.cpuUsage();
    costs.push(
      (after.user + after.system - before.user - before.system) / 1000,
    );
    times.push(performance.now() - start);
  }
  times.sort((a, b) => a - b);
  costs.sort((a, b) => a - b);
  console.log(
    name,
    costs[10].toFixed(3),
    times[10].toFixed(3),
    times[0].toFixed(3),
    times[20].toFixed(3),
  );
}
const prev = structuredClone(games);
console.log(
  rows.length,
  games.length,
  cards.length,
  shareSnapshot(prev, games) === prev,
);
const empty = new Set();
measure("groupGames", () => groupGames(rows));
measure("shareSnapshot(equal)", () => shareSnapshot(prev, games));
measure("groupBrowseGames", () => groupBrowseGames(games));
measure(
  "browseGames(default)",
  () => browseGames(cards, defaultFilters, empty),
);
measure(
  "browseGames(size-desc, ties)",
  () => browseGames(cards, { ...defaultFilters, sort: "size-desc" }, empty),
);
measure("discoverRows", () => discoverRows(cards, "2026-12-22"));
measure(
  "choiceCounts(region)",
  () =>
    choiceCounts(cards, defaultFilters, empty, empty, "region", [
      "",
      ...regionChoices,
      "unknown",
    ]),
);
measure("searchGames(warm)", () => searchGames(cards, "star"));
console.log("search hits", sink.length);

```

## Allocation counts in a separate build

After timing, add `if task == "extra" { extra(); return; }` immediately after the task argument is read in main. Append this block to the driver and run `cargo run --release --locked --offline -- extra`. Keep the allocator out of timed runs. Counts include the map and sort scratch buffers, exclude source decoding and include any reallocation as a new allocation.

```rust
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
struct Count;
#[global_allocator]
static GLOBAL: Count = Count;
static BYTES: AtomicUsize = AtomicUsize::new(0);
static CALLS: AtomicUsize = AtomicUsize::new(0);
unsafe impl GlobalAlloc for Count {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        CALLS.fetch_add(1, Relaxed);
        BYTES.fetch_add(l.size(), Relaxed);
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) }
    }
}
fn extra() {
    use std::collections::{BTreeMap, HashMap};
    let gz = fs::read("store/data/games.pb.gz").unwrap();
    let mut r = vec![0; wire::inflated_size(&gz, wire::PART_LIMITS[0]).unwrap()];
    wire::inflate(&gz, &mut r).unwrap();
    let original = GamesPackage::decode(&r[..]).unwrap().games;
    let mut titles = HashMap::new();
    for (o, g) in original.iter().enumerate() {
        for t in &g.playstation_title_ids {
            titles
                .entry(t)
                .or_insert_with(std::collections::HashSet::new)
                .insert(o);
        }
    }
    println!(
        "title_ids total={} distinct={} multi_owner={}",
        original
            .iter()
            .map(|g| g.playstation_title_ids.len())
            .sum::<usize>(),
        titles.len(),
        titles.values().filter(|s| s.len() > 1).count()
    );
    let report = |tag: &str| {
        let n = CALLS.load(Relaxed);
        let b = BYTES.load(Relaxed);
        println!("{tag}: allocations {n}, bytes requested {b}");
    };
    let reset = || {
        BYTES.store(0, Relaxed);
        CALLS.store(0, Relaxed);
    };
    let mut published = BTreeMap::new();
    reset();
    published.extend(
        original
            .iter()
            .map(|game| (game.orbit_id.clone(), game.clone())),
    );
    report("map extend");
    black_box(&published);
    for scenario in ["as-published", "permuted"] {
        let mut games = original.clone();
        if scenario == "permuted" {
            let mut seed = 7u64;
            for i in (1..games.len()).rev() {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                games.swap(i, ((seed >> 32) as usize) % (i + 1));
            }
        }
        let mut cmp = 0;
        reset();
        games.sort_by(|a, b| {
            cmp += 1;
            (a.title.to_lowercase(), &a.orbit_id).cmp(&(b.title.to_lowercase(), &b.orbit_id))
        });
        report(scenario);
        println!("comparisons {cmp}");
        black_box(&games);
    }
}

```
