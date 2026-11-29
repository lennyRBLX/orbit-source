import assert from "node:assert/strict";
import test from "node:test";
import { build } from "esbuild";
import { fileURLToPath } from "node:url";

const { outputFiles } = await build({
  stdin: {
    contents: 'export * from "./browse"; export { gameState, groupById, installedGameIds } from "./collection";',
    resolveDir: fileURLToPath(new URL("../src", import.meta.url)),
  },
  bundle: true, write: false, format: "esm", platform: "node",
});
const { browseGames, choiceCounts, defaultFilters, discoverRows, gameState, groupById, installedGameIds, searchGames } = await import(
  `data:text/javascript;base64,${Buffer.from(outputFiles[0].text).toString("base64")}`
);

const us = { sourceId: "a", format: "PKG", region: "USA", platform: "ps5", sizeBytes: 10e9, titleId: "PPSA11111" };
const eu = { ...us, sourceId: "b", region: "EUR", sizeBytes: 50e9, titleId: "PPSA22222", tags: ["exclusive"], compression: "zip", torboxHosts: ["sub.example.org"] };
const games = [
  { id: "one", title: "Alpha", baseGameTitle: "Base", genre: "RPG / Racing", releases: [us, eu, eu],
    insights: { metacritic: {score: 80}, howLongToBeat: {mainMinutes: 300, extrasMinutes: 1200} } },
  { id: "two", title: "Beta", releases: [{ ...us, homebrew: true, region: "", sizeBytes: 0 }] },
  { id: "three", title: "Delta", addonType: "content-pack", releases: [{ ...eu, sizeBytes: 100e9, platform: "ps4" }] },
  { id: "empty", title: "No options", releases: [] },
];
const favorites = new Set(["one", "three"]);
const installed = new Set(["one"]);
const torbox = new Set(["example.org"]);

test("each menu counts distinct games with only its own filter replaced", () => {
  const choices = {
    platform: ["", "ps4", "ps5", "homebrew"], source: ["", "a", "b", "torbox"],
    format: ["", "PKG", "ZIP", "ZSTD"], tags: ["", "exclusive"], genres: ["", "Role Playing Games", "Driving/Racing"],
    region: ["", "USA", "EUR", "unknown"], size: ["", "small", "medium", "large", "huge"],
    hideInstalled: ["", "hide"], addonType: ["", "content-pack"], minimumScore: ["", "70", "80", "90"],
    playtimeRange: ["", "under5", "5to10", "20to40"],
  };
  for (const selected of [
    {}, { query: "ppsa111", tags: ["exclusive"], source: ["a"] }, { collection: "favorites", region: "EUR", size: "medium" },
    { platform: "ps5", source: ["torbox"], format: ["ZIP", "obsolete"], playStyle: "extras" },
    { genres: ["Driving/Racing"], hideInstalled: true }, { minimumScore: "80", playtimeRange: "5to10" },
  ]) {
    const filters = { ...defaultFilters, ...selected };
    for (const [key, values] of Object.entries(choices)) {
      const counts = choiceCounts(games, filters, favorites, installed, key, values, torbox);
      for (const value of values) {
        const choice = Array.isArray(filters[key]) ? (value ? [value] : []) : key === "hideInstalled" ? value === "hide" : value;
        const matches = browseGames(games, { ...filters, [key]: choice }, favorites, installed, torbox);
        assert.equal(counts.get(value), matches.length, JSON.stringify({selected, key, value}));
      }
    }
  }
});

test("search preserves ordering and can match IDs on another release of a game", () => {
  const filters = { ...defaultFilters, sort: "size-desc" };
  const sorted = browseGames(games, filters, favorites);
  assert.deepEqual(sorted.map(g => g.id), ["three", "one", "two"]);
  assert.equal(searchGames(sorted, "   "), sorted);
  assert.deepEqual(searchGames(sorted, "  PpSa22222 ").map(g => g.id), ["three", "one"]);
  assert.deepEqual(searchGames(sorted, "alpha base ppsa11111").map(g => g.id), ["one"]);
  assert.deepEqual(browseGames(games, { ...filters, region: "USA", query: "ppsa22222" }, favorites).map(g => g.id), ["one"]);
  const refreshed = { ...games[0], title: "Renamed", releases: [us] };
  assert.deepEqual(searchGames([refreshed], "alpha"), []);
  assert.deepEqual(searchGames([refreshed], "renamed"), [refreshed]);
});

test("installed lookup honors the title ID, platform, availability and add-on exclusion", () => {
  const catalogue = [
    {id: "regional", releases: [us, eu]},
    {id: "other-platform", releases: [{...eu, platform: "ps4"}]},
    {id: "addon", releases: [{...eu, addonId: "extra"}]},
    {id: "legacy-ps4", releases: [{titleId: "CUSA77777"}]},
  ];
  const library = [
    {titleId: eu.titleId, platform: "ps5", onDrive: true},
    {titleId: eu.titleId, platform: "ps4", onDrive: false, installed: false},
    {titleId: "CUSA77777", platform: "ps4", installed: true},
  ];
  assert.deepEqual([...installedGameIds(catalogue, library)], ["regional", "legacy-ps4"]);
  assert.equal(installedGameIds(catalogue, []).size, 0);
});

test("Home reserves pinned picks, keeps stable ties at the rail limits and fills from recent additions", () => {
  const game = (id, fields) => ({id, title: "Tie", releases: [], ...fields});
  const pins = Array.from({length: 41}, (_, i) => game("pin" + i, {newOnOrbitRank: 1}));
  const latest = Array.from({length: 21}, (_, i) => game("latest" + i, {releaseDate: "2026-03-01"}));
  const today = "2026-03-01";
  const full = discoverRows([...pins, ...latest], today);
  assert.deepEqual(full.newlyAdded, pins.slice(0, 40));
  assert.deepEqual(full.latestGames, latest.slice(0, 20));

  const recent = Array.from({length: 42}, (_, i) => game("recent" + i, {
    addedAt: new Date(Date.UTC(2026, 1, i + 1)).toISOString(),
    releaseDate: i % 2 ? "2026-04-01" : undefined,
  }));
  const pinned = game("pinned", {newOnOrbitRank: 7, releaseDate: today});
  const invalid = game("invalid", {addedAt: "invalid", newOnOrbitRank: 101});
  const rows = discoverRows([invalid, pinned, ...latest, ...recent], today);
  assert.deepEqual(rows.latestGames, latest.slice(0, 20));
  const newest = recent.slice(-39).reverse();
  assert.deepEqual(rows.newlyAdded, [pinned, ...newest.filter(g => g.releaseDate), ...newest.filter(g => !g.releaseDate)]);
});

test("Home badges retain the first highest-priority match across a game's releases", () => {
  const release = {...us, id: "main", filename: "one.pkg"};
  const alt = {...release, id: "alt", filename: "alt.pkg"};
  const game = {releases: [release, alt]};
  const job = {releaseId: alt.id, titleId: alt.titleId, format: alt.format, filename: alt.filename, total: alt.sizeBytes};
  const complete = {...job, status: "complete"}, active = {...job, status: "downloading"};
  const library = [{...release, path: "/folder/one.pkg", onDrive: true}];
  const indexed = groupById(library, g => g.titleId);
  const badge = jobs => gameState(game, groupById(jobs, j => j.releaseId), indexed);
  assert.equal(badge([complete, active]).job, active);
  assert.equal(badge([complete]).libraryGame, library[0]);
  const duplicate = {...active};
  assert.equal(badge([active, duplicate]).job, active);
});
