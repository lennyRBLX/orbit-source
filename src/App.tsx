import { insightSorts, playStyles, playStyleLabels, scoreChoices, timeChoices } from "./insights";
import { addonTypes, addonCountLabel } from "./AddonInfo";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { useOrbit } from "./useOrbit";
import { catalogueAnchor, groupBrowseGames, useCatalogueMetadata, useTitleDetails } from "./catalog";
import { useController } from "./controller";
import { Backdrop, GameTile, Icon, Modal, StorageRows } from "./components";
import { FreeSpaceHost } from "./FreeSpace";
import { GameRail, type RailMemory } from "./GameRail";
import { placeOf, restorePlace, type Place } from "./returnPlace";
import { Details } from "./Details";
import { Downloads } from "./Downloads";
import { Library } from "./Library";
import { useLibrary } from "./useLibrary";
import { LibraryIcons } from "./Artwork";
import { StorageOverview } from "./LibraryActions";
import { gameState, groupById, installedGameIds } from "./collection";
import { Select } from "./Select";
import { BrowserNotice } from "./BrowserNotice";
import { UpdateNotice } from "./UpdateNotice";
import { AnnouncementNotice } from "./AnnouncementNotice";
import { Loader } from "./Loader";
import { DownloadRetrySettings } from "./DownloadRetrySettings";
import { DownloadConnections, DownloadLimit } from "./DownloadLimit";
import { NotificationSettings } from "./NotificationSetting";
import { DefaultDrive } from "./DefaultDrive";
import { OrbitZeroSetting } from "./OrbitZeroSetting";
import { ArchiveSetting } from "./ArchiveSetting";
import { PackageSetting } from "./PackageSetting";
import { PowerSetting } from "./PowerSetting";
import { HistorySetting } from "./HistoryRemoval";
import { Pairing } from "./Pairing";
import type { Game, LibraryTarget } from "./types";
import { browseGames, browsePage, searchGames, catalogueGenres, catalogueTags, choiceCounts, discoverRows, defaultFilters, downloadFormats, releaseFormat, CATALOG_STEP, DOWNLOAD_FORMATS, TAGS, TORBOX_SOURCE, type BrowseFilters, type CountedFilter } from "./browse";
import { torboxSources, useDebrid } from "./Debrid";
import { SavedFilters } from "./SavedFilters";
import { useInfiniteList } from "./infiniteList";
import {
  parseBrowserHandoff,
  handoffGame,
  type BrowserSelection,
} from "./browserHandoff";
import { t, tn, formatNumber } from "./i18n";
import { useInterfacePrefs } from "./interfaces/choice";
import { FavoriteNotice } from "./FavoriteNotice";
import { InterfaceShell } from "./interfaces/Shell";
import { SettingsPage, type SettingsSection } from "./interfaces/SettingsPage";
import { Glyph } from "./interfaces/Glyph";
const emptyIds: ReadonlySet<string> = new Set();
const defaultAddonFilters = { ...defaultFilters, sort: "added" };

// Keep the sorted result set reusable while only the text in the search box changes.
function useBrowseFilters(initial: BrowseFilters) {
  const [criteria, setCriteria] = useState(initial);
  const [query, setQuery] = useState("");
  const filters = useMemo(() => query ? { ...criteria, query } : criteria, [criteria, query]);
  function replace(next: BrowseFilters) {
    setQuery(next.query);
    setCriteria({ ...next, query: "" });
  }
  return { criteria, filters, setCriteria, setQuery, replace };
}

export default function App() {
  const orbit = useOrbit();
  const iface = useInterfacePrefs().prefs.name;
  const [handoffHash, setHandoffHash] = useState(() => window.location.hash);
  const [handoffReady, setHandoffReady] = useState("");
  const [handoff, setHandoff] = useState<BrowserSelection | null>(null);
  const [handoffError, setHandoffError] = useState("");
  useEffect(() => {
    const changed = () => {
      setHandoffReady("");
      setHandoffHash(window.location.hash);
    };
    window.addEventListener("hashchange", changed);
    return () => window.removeEventListener("hashchange", changed);
  }, []);
  useEffect(() => {
    if (!handoffHash.startsWith("#download?")) return;
    let current = true;
    void orbit.refresh().then(() => {
      if (current) setHandoffReady(handoffHash);
    });
    return () => {
      current = false;
    };
  }, [handoffHash, orbit.refresh]);
  const [tab, setTab] = useState<
      "Discover" | "Browse" | "Add-ons" | "Library" | "Downloads"
    >("Discover"),
    [gameId, setGameId] = useState<string | null>(() =>
      new URLSearchParams(window.location.search).get("game"),
    ),
    [focusedId, setFocusedId] = useState("");
  const [addonBase, setAddonBase] = useState("");
  const [focusedRail, setFocusedRail] = useState<"added" | "latest">("added");
  const selectAdded = useCallback((id: string) => {
    setFocusedRail("added");
    setFocusedId(id);
  }, []);
  const selectLatest = useCallback((id: string) => {
    setFocusedRail("latest");
    setFocusedId(id);
  }, []);
  useEffect(() => {
    if (
      !handoffHash.startsWith("#download?") ||
      handoffReady !== handoffHash ||
      orbit.error ||
      !orbit.ready ||
      !orbit.system?.paired
    )
      return;
    const selection = parseBrowserHandoff(handoffHash);
    const selected = selection && handoffGame(selection, [...orbit.games, ...orbit.addons]);
    setHandoffError(
      selected
        ? ""
        : t("This download option is no longer available."),
    );
    setHandoff(selected ? selection : null);
    setGameId(selected?.id || null);
    setTab("Browse");
    // Consumed once; polling and reloads must not override later user choices.
    window.history.replaceState(
      null,
      "",
      window.location.pathname + window.location.search,
    );
    setHandoffHash("");
    setHandoffReady("");
  }, [
    handoffHash,
    handoffReady,
    orbit.error,
    orbit.ready,
    orbit.system?.paired,
    orbit.games,
    orbit.addons,
  ]);
  const [storageOpen, setStorageOpen] = useState(false),
    [notificationsOpen, setNotificationsOpen] = useState(false),
    [zeroOpen, setZeroOpen] = useState(false),
    [autoOpen, setAutoOpen] = useState(false),
    [pairOpen, setPairOpen] = useState(false),
    [savedOpen, setSavedOpen] = useState(false);
  const [settingsSection, setSettingsSection] = useState<"debrid" | undefined>();
  // Crossbar, Cinema and Panorama show settings as a page of sections.
  const [settingsPage, setSettingsPage] = useState<SettingsSection | null>(null);
  const settingsReturn = useRef<(() => void) | null>(null);
  const closeSettings = useCallback((restoreSelection = true) => {
    setAutoOpen(false);
    setSettingsPage(null);
    setSettingsSection(undefined);
    const onReturn = settingsReturn.current;
    settingsReturn.current = null;
    if (restoreSelection) onReturn?.();
  }, []);
  const [libraryTarget, setLibraryTarget] = useState<LibraryTarget | null>(
    null,
  );
  const [downloadTarget, setDownloadTarget] = useState<string | null>(null);
  const [heroFavoriteBusy, setHeroFavoriteBusy] = useState(false);
  const [heroFavoriteError, setHeroFavoriteError] = useState("");
  const library = useLibrary(
    !!orbit.system?.paired,
    tab === "Library" || storageOpen || settingsPage === "storage",
  );
  const browseCatalogue = useMemo(() => groupBrowseGames(orbit.games), [orbit.games]);
  const inventory = library.snapshot?.status === "ready" ? library.snapshot.games : undefined;
  const libraryIcons = useMemo(() => {
    const icons = new Map<string, string>();
    for (const game of inventory || []) if (game.icon) icons.set(game.titleId, game.icon);
    return icons;
  }, [inventory]);
  const displayGames = tab === "Browse" ? browseCatalogue.games : orbit.games;
  const allGames = useMemo(() => displayGames.concat(orbit.addons), [displayGames, orbit.addons]);
  // Progress changes the job objects on each poll. Catalogue membership only
  // depends on release IDs and the library inventory.
  const libraryGames = library.stale ? undefined : library.snapshot?.games;
  const showCollection = tab === "Browse" || tab === "Discover" || tab === "Add-ons";
  const jobsByRelease = useMemo(() => groupById(showCollection ? orbit.jobs : [], j => j.releaseId), [showCollection, orbit.jobs]);
  const jobReleaseKey = useMemo(() => JSON.stringify([...jobsByRelease.keys()]), [jobsByRelease]);
  const libraryByTitle = useMemo(() => groupById(showCollection && libraryGames ? libraryGames : [], g => g.titleId), [showCollection, libraryGames]);
  const collectionGames = useMemo(() => {
    if (!showCollection) return [];
    const jobReleases = new Set<string>(JSON.parse(jobReleaseKey));
    if (!jobReleases.size && !libraryByTitle.size) return [];
    return allGames.filter(game => game.releases.some(r => jobReleases.has(r.id) || libraryByTitle.has(r.titleId)));
  }, [showCollection, allGames, jobReleaseKey, libraryByTitle]);
  const collectionStates = useMemo(() => {
    const states = new Map<string, ReturnType<typeof gameState>>();
    for (const game of collectionGames) {
      const state = gameState(game, jobsByRelease, libraryByTitle);
      if (state) states.set(game.id, state);
    }
    return states;
  }, [collectionGames, jobsByRelease, libraryByTitle]);
  const gameFilters = useBrowseFilters(defaultFilters);
  const addonFilters = useBrowseFilters(defaultAddonFilters);
  const addonsPage = tab === "Add-ons";
  const { criteria, filters, setCriteria, setQuery, replace } = addonsPage ? addonFilters : gameFilters;
  const catalogueGames = addonsPage ? orbit.addons : browseCatalogue.games;
  const gameTags = useMemo(() => catalogueTags(orbit.games), [orbit.games]);
  const gameGenres = useMemo(() => catalogueGenres(browseCatalogue.games), [browseCatalogue]);
  const { sourceNames, formatValues, hasHomebrew } = useMemo(() => {
    const sourceNames = new Map<string, string>();
    const formats = new Set<string>();
    let hasHomebrew = false;
    for (const game of catalogueGames) {
      for (const release of game.releases) {
        for (const source of release.downloadSources ?? [release.sourceId])
          sourceNames.set(source, source === "remote" ? t("Community catalogues") : release.provider);
        for (const format of release.downloadFormats ?? [releaseFormat(release)])
          formats.add(format.toUpperCase());
        if (release.compression) formats.add(release.compression.toUpperCase());
        if (release.homebrew) hasHomebrew = true;
      }
    }
    const formatValues = Object.keys(DOWNLOAD_FORMATS).filter((format) => formats.has(format.toUpperCase()));
    return { sourceNames, formatValues, hasHomebrew };
  }, [catalogueGames]);
  const savedCount = orbit.savedFilters.filter((s) => s.page === (addonsPage ? "addons" : "games")).length;
  const defaultSort = addonsPage ? "added" : "release";
  const catalogueCount = (count: number) => addonsPage ? addonCountLabel(count) : tn(count, "{count} game", "{count} games");
  const [filtersOpen, setFiltersOpen] = useState(false);
  const [updateAvailable, setUpdateAvailable] = useState(false);
  const query = filters.query;
  const selectedGame = (tab === "Browse" && gameId ? browseCatalogue.byId.get(gameId) : undefined)
    ?? (gameId ? allGames.find((entry) => entry.id === gameId) : undefined);
  const titleDetails = useTitleDetails(selectedGame, orbit.system,
    tab === "Browse" ? filters.platform : undefined);
  const thumbnails = titleDetails.data?.thumbnailUrls;
  const game = useMemo(() => {
    if (!selectedGame || !thumbnails?.length) return selectedGame;
    const anchor = catalogueAnchor(selectedGame);
    const thumbnailUrls = anchor
      ? [`/api/v1/art/${anchor.baseGameId || anchor.gameId}/thumbnail`]
      : thumbnails;
    return { ...selectedGame, thumbnailUrls };
  }, [selectedGame, thumbnails]);
  const detailsOpen = !!selectedGame;
  useLayoutEffect(() => {
    // Details have denser controls than the storefront. Keep their scale local
    // to this screen, including combobox menus rendered in a portal. Before
    // paint, so a list coming back is measured at its own scale.
    document.documentElement.classList.toggle("details-open", detailsOpen);
    return () => document.documentElement.classList.remove("details-open");
  }, [detailsOpen]);
  const search = useRef<HTMLInputElement>(null),
    returnTo = useRef(""),
    returnAt = useRef<Place | null>(null);
  const rails = useRef<Record<string, RailMemory>>({
    latest: { left: 0, focusId: "", height: 0 },
    added: { left: 0, focusId: "", height: 0 },
  });
  const favorites = useMemo(() => new Set(orbit.favorites.map((id) =>
    tab === "Browse" ? browseCatalogue.byId.get(id)?.id ?? id : id)), [orbit.favorites, tab, browseCatalogue]);
  async function setFavorite(id: string, value: boolean) {
    if (tab === "Browse" && !value) {
      for (const saved of orbit.favorites) {
        if ((browseCatalogue.byId.get(saved)?.id ?? saved) === id) await orbit.favorite(saved, false);
      }
    } else await orbit.favorite(id, value);
  }
  function filter<K extends Exclude<keyof BrowseFilters, "query">>(
    key: K,
    value: BrowseFilters[K],
  ) {
    setCriteria((current) => ({ ...current, [key]: value }));
  }
  // A multiple-choice filter: the option ticked or unticked; "" (All …) clears it.
  function toggle(key: "source" | "format" | "tags" | "genres", value: string) {
    setCriteria((current) => ({
      ...current,
      [key]: !value ? [] : current[key].includes(value) ? current[key].filter((v) => v !== value) : [...current[key], value],
    }));
  }
  function resetFilters() {
    replace({...defaultFilters, sort: defaultSort});
    if (addonsPage) setAddonBase("");
  }
  const back = useCallback(() => {
    if (pairOpen) setPairOpen(false);
    else if (savedOpen) setSavedOpen(false);
    else if (storageOpen) setStorageOpen(false);
    else if (notificationsOpen) setNotificationsOpen(false);
    else if (zeroOpen) setZeroOpen(false);
    else if (autoOpen || settingsPage) closeSettings();
    else if (game) setGameId(null);
    else if (tab === "Add-ons" && addonBase) { setGameId(addonBase); setTab("Browse"); setAddonBase(""); }
    else if (tab !== "Discover") {
      setTab("Discover");
      requestAnimationFrame(() => {
        const first = document.querySelector<HTMLElement>(".hero .primary");
        first?.focus({ preventScroll: true });
      });
    }
  }, [game, tab, addonBase, storageOpen, notificationsOpen, zeroOpen, autoOpen, settingsPage, pairOpen, savedOpen, closeSettings]);
  const consoleBrowser =
    orbit.system?.platform === "ps5" && !!orbit.system.localSessionAvailable;
  useController(back, consoleBrowser);
  // Games in the PS5's Library, for Hide installed games. Like the TV app, the
  // last scan still counts while the Library rescans.
  const installedGames = useMemo(() => {
    const games = library.snapshot?.status === "ready" ? library.snapshot.games : [];
    return installedGameIds(addonsPage ? orbit.games : browseCatalogue.games, games);
  }, [addonsPage, orbit.games, browseCatalogue, library.snapshot?.status, library.snapshot?.games]);
  const pageGames = useMemo(
    () => addonsPage && addonBase ? catalogueGames.filter(g => g.baseGameId === addonBase) : catalogueGames,
    [catalogueGames, addonsPage, addonBase],
  );
  // Source's "TorBox available" choice, offered while TorBox is connected (or still chosen).
  const debrid = useDebrid(!!orbit.system?.paired && (tab === "Browse" || tab === "Add-ons"));
  const torbox = useMemo(() => torboxSources(debrid.status), [debrid.status]);
  const torboxChoice = !!debrid.status?.connected || filters.source.includes(TORBOX_SOURCE);
  const sourceLabels = useMemo(
    () => new Map([...sourceNames, ...(torboxChoice ? [[TORBOX_SOURCE, t("TorBox available")] as const] : [])]),
    [sourceNames, torboxChoice],
  );
  const selectedFavorites = criteria.collection === "favorites" ? favorites : emptyIds;
  const hiddenGames = criteria.hideInstalled ? installedGames : emptyIds;
  const selectedHosts = criteria.source.includes(TORBOX_SOURCE) ? torbox : emptyIds;
  const sortedGames = useMemo(
    () => browseGames(pageGames, criteria, selectedFavorites, hiddenGames, selectedHosts),
    [pageGames, criteria, selectedFavorites, hiddenGames, selectedHosts],
  );
  const filtered = useMemo(() => searchGames(sortedGames, query), [sortedGames, query]);
  // Counts appear only in the expanded listbox. Each menu requests its own facet.
  const choices = useMemo(() => {
    const count = (key: CountedFilter, values: string[]) => () => choiceCounts(pageGames, filters, favorites, installedGames, key, values, torbox);
    return {
      minimumScore: count("minimumScore",scoreChoices),
      playtimeRange: count("playtimeRange",timeChoices),
      platform: count("platform", ["", "ps5", "ps4", "homebrew"]),
      source: count("source", ["", ...sourceLabels.keys()]),
      format: count("format", ["", ...formatValues]),
      tags: count("tags", ["", ...gameTags]),
      genres: count("genres", ["", ...gameGenres]),
      region: count("region", ["", "EUR", "USA", "JPN", "ASIA", "unknown"]),
      size: count("size", ["", "small", "medium", "large", "huge"]),
      hideInstalled: count("hideInstalled", ["", "hide"]),
      addonType: count("addonType", ["", ...Object.keys(addonTypes)]),
    };
  }, [pageGames, filters, favorites, installedGames, torbox, sourceLabels, formatValues, gameTags, gameGenres]);
  const browseReset = useMemo(() => ({filters, addonBase, tab}), [filters, addonBase, tab]);
  const [position, setPosition] = useState({ reset: browseReset, page: 0 });
  const currentPage = useMemo(() => browsePage(filtered, position.reset === browseReset ? position.page : 0),
    [filtered, position, browseReset]);
  if (position.reset !== browseReset || position.page !== currentPage.page)
    setPosition({ reset: browseReset, page: currentPage.page });
  const visibleGames = useCatalogueMetadata(
    currentPage.games, !detailsOpen && !settingsPage && (tab === "Browse" || addonsPage), orbit.system,
  );
  function changeBrowsePage(page: number) {
    setPosition({ reset: browseReset, page });
    setFocusedId("");
    requestAnimationFrame(() => {
      const results = document.getElementById("browse-results");
      results?.querySelectorAll<HTMLElement>(".cn-rows, .xb-track").forEach(
        (element) => element.scrollTo(0, 0),
      );
      const panorama = results?.closest<HTMLElement>(".pn-page");
      panorama?.scrollTo(0, 0);
      const pagination = document.querySelector(".browse-pagination");
      pagination?.scrollIntoView({ block: "nearest" });
      if (document.activeElement === document.body || pagination?.contains(document.activeElement) &&
          (document.activeElement as HTMLButtonElement).disabled)
        pagination?.querySelector<HTMLElement>("button:not([disabled])")?.focus({ preventScroll: true });
    });
  }
  const discoverGames = useMemo(
    () =>
      browseGames(
        orbit.games,
        { ...defaultFilters, sort: "size-desc" },
        new Set(),
      ),
    [orbit.games],
  );
  const showDiscoverGrid = iface === "store" && !game && tab === "Discover";
  const discoverList = useInfiniteList(showDiscoverGrid ? discoverGames.length : 0, CATALOG_STEP);
  const discoverVisible = useMemo(() => discoverGames.slice(0, discoverList.visible), [discoverGames, discoverList.visible]);
  const { latestGames, newlyAdded } = useMemo(
    () => discoverRows(orbit.games, new Date().toISOString().slice(0, 10)), [orbit.games],
  );
  const active = orbit.jobs.filter((j) =>
    ["queued", "downloading", "retrying", "verifying", "waiting-extraction", "inspecting", "extracting"].includes(j.status),
  ).length;
  // Start with the first rail so the hero and highlighted tile agree.
  const focusGames = addonsPage ? orbit.addons : displayGames;
  const focusedGame = useMemo(() => focusedId ? focusGames.find((g) => g.id === focusedId) : undefined, [focusGames, focusedId]);
  const focused =
    focusedGame ||
    (addonsPage ? filtered[0] : undefined) ||
    newlyAdded[0] ||
    latestGames[0] ||
    orbit.games[0];
  const firstCovers = window.innerWidth < 700 ? 3 : 6;
  const discover = tab === "Discover" && !game;
  useEffect(() => {
    if (
      orbit.games.length &&
      document.activeElement === document.body &&
      !document.querySelector('[role="dialog"]')
    )
      document
        .querySelector<HTMLElement>(".browse-grid .game-tile, .hero .primary")
        ?.focus({ preventScroll: true });
  }, [orbit.games.length]);
  useEffect(() => {
    if (orbit.ready && gameId && !game) setGameId(null);
  }, [gameId, game, orbit.ready]);
  useLayoutEffect(() => {
    // Returning from a game page puts the list back where it was, before it
    // paints, with focus on the tile that opened it.
    if (game || !returnTo.current) return;
    const tile = document.querySelector<HTMLElement>(returnTo.current);
    if (tile && returnAt.current) restorePlace(tile, returnAt.current);
    tile?.focus({ preventScroll: true });
    returnTo.current = "";
    returnAt.current = null;
  }, [detailsOpen]);
  const open = useCallback((g: Game) => {
    const row = document.activeElement
      ?.closest("[data-row]")
      ?.getAttribute("data-row");
    returnTo.current = `${row ? `[data-row="${row}"] ` : ""}[data-game="${g.id}"]`;
    returnAt.current = placeOf(document.querySelector(returnTo.current));
    setHandoff(null);
    setGameId(g.id);
  }, []);
  function go(next: typeof tab) {
    setHandoff(null);
    setGameId(null);
    setSettingsPage(null);
    setTab(next);
    setDownloadTarget(null);
    setLibraryTarget(null);
    if (next === "Browse" || next === "Add-ons")
      requestAnimationFrame(() => {
        const first = document.querySelector<HTMLElement>(
          ".browse-grid .game-tile",
        );
        (first || search.current)?.focus({ preventScroll: true });
      });
  }
  function openLibrary(target: Omit<LibraryTarget, "request">) {
    go("Library");
    setStorageOpen(false);
    setLibraryTarget({ ...target, request: Date.now() });
  }
  function openDownload(id?: string) {
    go("Downloads");
    setDownloadTarget(id || null);
  }
  function showSearch() {
    go(addonsPage ? "Add-ons" : "Browse");
    requestAnimationFrame(() => search.current?.focus());
  }
  function paired(action: () => void) {
    return () => (orbit.system?.paired ? action() : setPairOpen(true));
  }
  // Pieces every interface draws the same way: the notices, the screens
  // with their own state (a game, Library, Downloads) and today's Browse
  // controls. Each interface only arranges them.
  const noticesNode = (
    <>
      <UpdateNotice
        enabled={!!orbit.system?.paired && orbit.system.platform !== "desktop"}
        hidden={autoOpen || pairOpen || storageOpen || notificationsOpen || zeroOpen}
        onViewUpdate={() => { setSettingsPage("updates"); if (iface === "store") setAutoOpen(true); }}
        onAvailable={setUpdateAvailable}
      />
      <AnnouncementNotice
        enabled={!!orbit.system?.paired}
        hidden={autoOpen || pairOpen || storageOpen || notificationsOpen || zeroOpen}
      />
      {orbit.error && (
        <div className="connection-error" role="status">
          {orbit.error}
          <button onClick={() => void orbit.reconnect()}>{t("Reconnect")}</button>
        </div>
      )}
      {orbit.system && !orbit.system.stateHealthy && (
        <div className="connection-error" role="alert">
          {t(
            "Orbit cannot save its queue. Check free space on the console’s internal storage.",
          )}
        </div>
      )}
      <BrowserNotice
        session={orbit.browser}
        cancel={orbit.cancelProvider}
        openQueue={openDownload}
        hidden={autoOpen || pairOpen || storageOpen || notificationsOpen || zeroOpen}
      />
    </>
  );
  const handoffNoticesNode = (
    <>
      {handoffError && (
        <div className="notice" role="alert">
          {handoffError}
          <button onClick={() => setHandoffError("")}>{t("Dismiss")}</button>
        </div>
      )}
      {handoffHash.startsWith("#download?") &&
        orbit.ready &&
        !orbit.system?.paired && (
          <div className="notice" role="status">
            {t(
              "Pair with your PS5 to continue with the game selected in the app.",
            )}
            <button onClick={() => setPairOpen(true)}>
              {t("Pair with your PS5")}
            </button>
          </div>
        )}
    </>
  );
  // Add-ons and Download all: Get everything.
  const bundleCatalog = {
    addons: orbit.addons,
    bundle: orbit.bundle,
    startBundle: orbit.startBundle,
    cancelBundle: orbit.cancelBundle,
    watchBundle: orbit.watchBundle,
  };
  const detailsNode = game ? (
    <Details
      key={`${game.id}:${handoff?.releaseId || ""}:${handoff?.storageId || ""}`}
      game={game}
      titleDetails={titleDetails}
      addonCount={orbit.addons.filter(a => a.baseGameId === game.id).length}
      openAddons={() => { addonFilters.replace(defaultAddonFilters); setAddonBase(game.id); go("Add-ons"); }}
      back={back}
      initialSelection={handoff && handoff.gameId === gameId ? handoff : undefined}
      browseFilters={tab === "Browse" || tab === "Add-ons" ? filters : undefined}
      browseTorbox={torbox}
      drives={orbit.storage}
      system={orbit.system}
      jobs={orbit.jobs}
      pair={() => setPairOpen(true)}
      download={orbit.download}
      browser={orbit.browser}
      openProvider={orbit.openProvider}
      fetchPspkgLinks={orbit.fetchPspkgLinks}
      downloadPspkgLink={orbit.downloadPspkgLink}
      openQueue={openDownload}
      library={library.stale ? [] : library.snapshot?.games || []}
      openLibrary={openLibrary}
      favorite={favorites.has(game.id)}
      setFavorite={(value) => setFavorite(game.id, value)}
      configureDebrid={(onReturn) => {
        settingsReturn.current = onReturn;
        if (iface === "store") {
          setSettingsSection("debrid");
          setAutoOpen(true);
        } else setSettingsPage("torbox");
      }}
      section={t(tab)}
      catalog={bundleCatalog}
    />
  ) : null;
  const browseSearchNode = (
    <label className="search-field">
      <Icon name="search" />
      <input
        ref={search}
        type="search"
        placeholder={t(addonsPage ? /* i18n */ "Search add-ons or base games" : "Search games or title ID")}
        aria-label={t(addonsPage ? /* i18n */ "Search add-ons or base games" : "Search games or title ID")}
        aria-controls="browse-results"
        value={query}
        onChange={(e) => {
          setQuery(e.target.value);
        }}
      />
    </label>
  );
  const browsePaginationNode = filtered.length > 0 && (
    <nav className="browse-pagination" aria-label={t("Browse pages")}>
      <button type="button" aria-controls="browse-results" disabled={currentPage.page === 0}
        onClick={() => changeBrowsePage(currentPage.page - 1)}>{t("Previous")}</button>
      <span aria-live="polite" aria-atomic="true">
        {t("Page {page} of {count}", {
          page: formatNumber(currentPage.page + 1), count: formatNumber(currentPage.pageCount),
        })}
      </span>
      <button type="button" aria-controls="browse-results" disabled={currentPage.page + 1 === currentPage.pageCount}
        onClick={() => changeBrowsePage(currentPage.page + 1)}>{t("Next")}</button>
    </nav>
  );
  const browseControlsNode = (
    <div className="browse-controls">
      {addonsPage ? <div className="collection-tabs" role="group" aria-label={t("Add-ons")}>
        <button aria-pressed={!addonBase} onClick={()=>setAddonBase("")}>{t("All add-ons")}</button>
        {addonBase && <span className="browse-base-name">{orbit.games.find(g=>g.id===addonBase)?.title}</span>}
      </div> : (
      <div
        className="collection-tabs"
        role="group"
        aria-label={t("Browse collection")}
      >
        <button
          aria-pressed={filters.collection === "all"}
          onClick={() => filter("collection", "all")}
        >
          {t("All games")}
        </button>
        <button
          aria-pressed={filters.collection === "favorites"}
          onClick={() =>
            orbit.system?.paired
              ? filter("collection", "favorites")
              : setPairOpen(true)
          }
        >
          {t("Favourites")}
        </button>
      </div>
      )}
      <button
        className="filter-toggle"
        aria-expanded={filtersOpen}
        aria-controls="browse-filters"
        onClick={() => setFiltersOpen((value) => !value)}
      >
        {t("Filters and sort")}
        {filters.source.length ||
        filters.format.length ||
        filters.tags.length || filters.genres.length ||
        filters.hideInstalled ||
        filters.region ||
        filters.platform ||
        filters.size ||
        filters.addonType || filters.sort !== defaultSort
          ? ` · ${t("Applied")}`
          : ""}{" "}
        {filtersOpen ? "▴" : "▾"}
      </button>
      <div
        id="browse-filters"
        className={`browse-selects ${filtersOpen ? "expanded" : ""}`}
      >
        <Select
          inlineLabel={iface !== "store"}
          label={t("Platform")}
          value={filters.platform}
          onChange={(value) => filter("platform", value)}
          getCounts={choices.platform} options={[
            { value: "", label: t("All platforms") },
            { value: "ps5", label: "PS5" },
            { value: "ps4", label: "PS4" },
            ...(hasHomebrew || filters.platform === "homebrew"
              ? [{ value: "homebrew", label: t("Homebrew") }] : []),
          ]}
        />
        <Select
          inlineLabel={iface !== "store"}
          label={t("Source")}
          value=""
          values={filters.source}
          onChange={(value) => toggle("source", value)}
          getCounts={choices.source} options={[
            { value: "", label: t("All sources") },
            ...Array.from(sourceLabels).map(([value, label]) => ({ value, label })),
          ]}
        />
        {addonsPage ? <Select inlineLabel={iface !== "store"} label={t("Type")} value={filters.addonType || ""}
          onChange={value=>filter("addonType",value)} getCounts={choices.addonType} options={[{value:"",label:t("All types")},...Object.entries(addonTypes).map(([value,label])=>({value,label:t(label)}))]} /> : (
        <Select
          inlineLabel={iface !== "store"}
          label={t("Format")}
          value=""
          values={filters.format}
          onChange={(value) => toggle("format", value)}
          getCounts={choices.format} options={[
            { value: "", label: t("All formats") },
            ...formatValues.map((value) => ({ value, label: t(DOWNLOAD_FORMATS[value]) })),
          ]}
        />
        )}
        {!addonsPage && gameGenres.length > 0 && (
          <Select inlineLabel={iface !== "store"} label={t("Genre")} value="" values={filters.genres}
            onChange={(value) => toggle("genres", value)}
            getCounts={choices.genres} options={[{ value: "", label: t("All genres") }, ...gameGenres.map((genre) => ({ value: genre, label: t(genre) }))]} />
        )}
        {!addonsPage && gameTags.length > 0 && (
          <Select
            inlineLabel={iface !== "store"}
            label={t("Tags")}
            value=""
            values={filters.tags}
            onChange={(value) => toggle("tags", value)}
            getCounts={choices.tags} options={[{ value: "", label: t("All tags") }, ...gameTags.map((tag) => ({ value: tag, label: t(TAGS[tag]) }))]}
          />
        )}
        {!addonsPage && <>
          <Select inlineLabel={iface !== "store"} label={t("Metacritic")} value={filters.minimumScore || ""} onChange={value=>filter("minimumScore",value)} getCounts={choices.minimumScore} options={scoreChoices.map(value=>({value,label:value?t("{score}+",{score:value}):t("Any score")}))} />
          <Select inlineLabel={iface !== "store"} label={t("Playtime")} value={filters.playtimeRange || ""} onChange={value=>filter("playtimeRange",value)} getCounts={choices.playtimeRange} options={timeChoices.map((value,index)=>({value,label:[t("Any playtime"),t("Under 5 hours"),t("5–10 hours"),t("10–20 hours"),t("20–40 hours"),t("40+ hours")][index]}))} />
          <Select inlineLabel={iface !== "store"} label={t("Play style")} value={filters.playStyle || "main"} onChange={value=>filter("playStyle",value)} options={playStyles.map((value,index)=>({value,label:t(playStyleLabels[index])}))} />
        </>}
        {!addonsPage && orbit.system?.paired && (
          <Select
            inlineLabel={iface !== "store"}
            label={t("Installed games")}
            value={filters.hideInstalled ? "hide" : ""}
            onChange={(value) => filter("hideInstalled", value === "hide")}
            getCounts={choices.hideInstalled} options={[
              { value: "", label: t("Show installed") },
              { value: "hide", label: t("Hide installed") },
            ]}
          />
        )}
        <Select
          inlineLabel={iface !== "store"}
          label={t("Region")}
          value={filters.region}
          onChange={(value) => filter("region", value)}
          getCounts={choices.region} options={[
            { value: "", label: t("All regions") },
            ...["EUR", "USA", "JPN", "ASIA"].map((value) => ({ value, label: value })),
            { value: "unknown", label: t("Unknown region") },
          ]}
        />
        <Select
          inlineLabel={iface !== "store"}
          label={t("Download size")}
          value={filters.size}
          onChange={(value) => filter("size", value)}
          getCounts={choices.size} options={[
            { value: "", label: t("Any size") },
            { value: "small", label: t("Under 10 GB") },
            { value: "medium", label: t("10–50 GB") },
            { value: "large", label: t("50–100 GB") },
            { value: "huge", label: t("100 GB or more") },
          ]}
        />
        <Select
          inlineLabel={iface !== "store"}
          label={t("Sort by")}
          value={filters.sort}
          onChange={(value) => filter("sort", value)}
          options={[
            { value: defaultSort, label: addonsPage ? t("Recently added") : `${t("Release date")} (${t("Newest first")})` },
            ...(!addonsPage ? [{ value: "added", label: t("Recently added") }] : []),
            { value: "title", label: t("Title A–Z") },
            { value: "title-desc", label: t("Title Z–A") },
            { value: "size", label: t("Smallest download") },
            { value: "size-desc", label: t("Largest download") },
            ...(!addonsPage ? insightSorts.map(option=>({...option,label:t(option.label)})) : []),
          ]}
        />
        {(filters.source.length ||
          filters.format.length ||
          filters.tags.length || filters.genres.length ||
          filters.hideInstalled ||
          filters.region ||
          filters.platform ||
          filters.size ||
          query ||
          filters.collection !== "all" ||
          filters.addonType || filters.sort !== defaultSort) && (
          <button className="reset-filters" onClick={resetFilters}>
            {iface !== "store" && <Glyph name="refresh" size={14} stroke={2} />}
            {t("Reset filters")}
          </button>
        )}
        <button
          className="saved-filters-open"
          onClick={() => (orbit.system?.paired ? setSavedOpen(true) : setPairOpen(true))}
        >
          {iface !== "store" && <Glyph name="star" size={14} stroke={2} />}
          {t("Saved filters")}
          {savedCount ? ` · ${formatNumber(savedCount)}` : ""}
        </button>
      </div>
      {(filters.sort === "size" || filters.sort === "size-desc") && (
        <p className="fine">
          {t(
            "Sorted by the smallest download option that matches your filters.",
          )}
        </p>
      )}
    </div>
  );
  const browseEmptyNode = (
    <div className="empty compact">
      <h2>{t(addonsPage ? /* i18n */ "No add-ons match these filters." : "No games found")}</h2>
      {catalogueGames.length > 0 && (
        <>
          <p>{filters.collection === "favorites"
            ? t("Save a game from its details page, or adjust your filters.")
            : t("Try another title, title ID or filter.")}</p>
          <button onClick={resetFilters}>{t("Reset filters")}</button>
        </>
      )}
    </div>
  );
  const libraryNode = (
    <Library
      model={library}
      target={libraryTarget}
      paired={!!orbit.system?.paired}
      pair={() => setPairOpen(true)}
      drives={orbit.storage}
      consoleBrowser={consoleBrowser}
    />
  );
  const downloadsNode = !orbit.system?.paired ? (
    <section className="page">
      <h1>{t("Downloads")}</h1>
      <div className="empty">
        <Icon name="download" />
        <h2>{t("See your PS5’s downloads")}</h2>
        <p>{t("Pair this device using the code shown on your PS5.")}</p>
        <button className="primary" onClick={() => setPairOpen(true)}>
          {t("Pair with your PS5")}
        </button>
      </div>
    </section>
  ) : (
    <Downloads
      jobs={orbit.jobs}
      power={orbit.system?.power}
      games={orbit.games}
      drives={orbit.storage}
      action={orbit.action}
      refresh={() => orbit.refresh()}
      browse={() => go("Browse")}
      targetId={downloadTarget}
      openLibrary={(job) => openLibrary({ titleId: job.titleId, path: job.path, title: job.title })}
      concurrent={orbit.system?.paired ? orbit.system.concurrentDownloads : undefined}
      deletePackages={orbit.system?.deletePackages === true}
      preferredDrive={orbit.system?.preferredStorage}
    />
  );
  const discoverEmptyNode = (
    <div className="empty">
      {(orbit.error || orbit.ready) ? <Icon name="sources" /> : <Loader />}
      <h1>{orbit.error
        ? t("Orbit isn’t reachable")
        : orbit.ready
          ? t("No games found")
          : t("Opening Orbit Store…")}</h1>
      {orbit.error && <p>{t("Check that Orbit is running on your PS5, then reconnect.")}</p>}
    </div>
  );
  const downloadsPanel = <>
    <p className="fine">{t("On this PS5")}</p>
          {orbit.system && <DownloadLimit value={orbit.system.concurrentDownloads ?? 1} refresh={() => orbit.refresh()} />}
          {typeof orbit.system?.downloadConnections === "number" && (
            <DownloadConnections value={orbit.system.downloadConnections} refresh={() => orbit.refresh()} />
          )}
          {orbit.system && <DownloadRetrySettings settings={orbit.system} refresh={() => orbit.refresh()} />}
          <PowerSetting system={orbit.system} jobs={orbit.jobs} refresh={() => orbit.refresh()} />
  </>;
  // Storage and downloads, the same in Store's dialog and the settings page.
  const storagePanel = (
    <>
          <StorageOverview
            feedback
            model={library}
            openGame={(g) =>
              openLibrary({ titleId: g.titleId, path: g.path, title: g.title })
            }
          />
          <h2 className="download-storage-heading">
            {t("Download destinations")}
          </h2>
          <p>
            {t("Downloads save inside the selected drive’s homebrew folder.")}
          </p>
          <StorageRows drives={orbit.storage} />
          {orbit.system?.paired && (
            <DefaultDrive drives={orbit.storage} preferred={orbit.system.preferredStorage} refresh={() => orbit.refresh()} />
          )}
          {orbit.system?.historyRemovalAvailable && <HistorySetting value={orbit.system.historyFiles || "ask"} refresh={()=>orbit.refresh()}/>}
          {orbit.system && (
            <ArchiveSetting
              enabled={orbit.system.deleteArchives !== false}
              extract={orbit.system.extractArchives}
              refresh={() => orbit.refresh()}
            />
          )}
          {typeof orbit.system?.deletePackages === "boolean" && (
            <PackageSetting
              enabled={orbit.system.deletePackages}
              refresh={() => orbit.refresh()}
            />
          )}

    </>
  );
  // Orbit Zero, the same in Store's dialog and the settings page.
  const zeroPanel = orbit.system?.paired ? <OrbitZeroSetting onConsole={consoleBrowser} /> : null;
  // Notifications, the same in Store's dialog and the settings page.
  const notificationsPanel = orbit.system?.notificationEvents ? (
    <NotificationSettings system={orbit.system} refresh={() => orbit.refresh()} />
  ) : null;
  const settingsNode = settingsPage || autoOpen ? (
    <SettingsPage
      section={settingsPage || (settingsSection === "debrid" ? "torbox" : "downloads")}
      choose={(section) => { setSettingsSection(undefined); setSettingsPage(section); }}
      system={orbit.system}
      updateAvailable={updateAvailable}
      storage={storagePanel}
      downloads={downloadsPanel}
      notifications={notificationsPanel}
      zero={zeroPanel}
      pairing={<Pairing inline system={orbit.system} pair={orbit.pair} close={() => closeSettings()} />}
    />
  ) : null;
  return (
    <LibraryIcons.Provider value={libraryIcons}>
    <div
      className={`app screen-${game ? "details" : tab.toLowerCase()} ${discover ? "discover" : ""} ${consoleBrowser ? "console-browser" : ""} iface-${iface}`}
      data-game={game?.id}
    >
      <PowerSetting countdownOnly system={orbit.system} jobs={orbit.jobs} refresh={() => orbit.refresh()} />
      {iface !== "store" ? (
        <InterfaceShell
          allGames={allGames}
          iface={iface}
          orbit={{ ...orbit, games: displayGames, favorite: setFavorite }}
          tab={tab}
          go={go}
          game={game}
          back={back}
          open={open}
          focused={focused}
          setFocusedId={setFocusedId}
          newlyAdded={newlyAdded}
          latestGames={latestGames}
          discoverGames={discoverGames}
          filtered={filtered}
          browseGames={visibleGames}
          filters={filters}
          filter={filter}
          favorites={favorites}
          collectionStates={collectionStates}
          openDownload={openDownload}
          openLibrary={(g) => openLibrary({ titleId: g.titleId, path: g.path, title: g.title })}
          active={active}
          paired={paired}
          openSettings={paired(() => setSettingsPage("downloads"))}
          settings={autoOpen ? null : settingsNode}
          updateAvailable={updateAvailable}
          openSearch={showSearch}
          consoleBrowser={consoleBrowser}
          nodes={{
            notices: noticesNode,
            handoffNotices: handoffNoticesNode,
            discoverEmpty: discoverEmptyNode,
            details: detailsNode,
            browseSearch: browseSearchNode,
            browseControls: browseControlsNode,
            browsePagination: browsePaginationNode,
            browseEmpty: browseEmptyNode,
            library: libraryNode,
            downloads: downloadsNode,
          }}
        />
      ) : (
        <>
      <Backdrop
        games={allGames}
        active={(discover && focused?.id) || ""}
        settle={discover}
        detailGame={game}
      />
      <header className="header">
        {(game || addonsPage) && (
          <button
            className="top-icon details-back"
            data-label={t("Back")}
            aria-label={t("Back")}
            onClick={back}
          >
            <Icon name="back" />
            <span>{t("Back")}</span>
          </button>
        )}
        <button
          className="brand"
          onClick={() => go("Discover")}
          aria-label={t("Orbit Store home")}
        >
          <img src="/orbit.svg" alt="" />
          Orbit Store
          <span className="beta-label">{t("Beta")}</span>
        </button>
        {/* A game page is its own screen: no tabs or tools, Circle or Back returns. */}
        {!game && (
          <>
            <nav className="main-nav" aria-label={t("Main navigation")}>
              {(["Discover", "Browse", "Library", "Downloads"] as const).map(
                (name) => (
                  <button
                    key={name}
                    className={tab === name ? "active" : ""}
                    aria-current={tab === name ? "page" : undefined}
                    onClick={() => go(name)}
                  >
                    {t(name)}
                    {name === "Downloads" && active > 0 && (
                      <span className="queue-count">{active}</span>
                    )}
                  </button>
                ),
              )}
            </nav>
            <div className="utilities">
              <button
                className="top-icon"
                data-label={t("Search")}
                data-command="search"
                aria-label={t("Search games")}
                onClick={showSearch}
              >
                <Icon name="search" />
              </button>
              <button
                className="top-icon"
                data-label={t("App settings")}
                aria-label={t("App settings")}
                onClick={paired(() => setAutoOpen(true))}
              >
                <Icon name="settings" />
              </button>
            </div>
          </>
        )}
      </header>
      {noticesNode}
      <main>
        {handoffNoticesNode}
        {game ? (
          detailsNode
        ) : tab === "Discover" ? (
          focused ? (
            <>
              <section className="hero" aria-live="polite">
                <p className="hero-eyebrow">{t("Discover")}</p>
                <h1><bdi>{focused.title}</bdi></h1>
                <p
                  className="tagline"
                  aria-hidden={!focused.tagline || undefined}
                >
                  <bdi>{focused.tagline}</bdi>
                </p>
                <div className="hero-actions">
                  <button className="primary" onClick={() => open(focused)}>
                    {t("View game")}
                  </button>
                  <button
                    className="hero-favorite icon-button"
                    aria-label={
                      favorites.has(focused.id)
                        ? t("Remove from favourites")
                        : t("Add to favourites")
                    }
                    aria-pressed={favorites.has(focused.id)}
                    disabled={heroFavoriteBusy}
                    onClick={paired(async () => {
                      setHeroFavoriteBusy(true);
                      setHeroFavoriteError("");
                      try {
                        await orbit.favorite(
                          focused.id,
                          !favorites.has(focused.id),
                        );
                      } catch (error) {
                        setHeroFavoriteError((error as Error).message);
                      } finally {
                        setHeroFavoriteBusy(false);
                      }
                    })}
                  >
                    <Icon name="heart" />
                  </button>
                </div>
                {heroFavoriteError && (
                  <p className="hero-action-error" role="alert">
                    {heroFavoriteError}
                  </p>
                )}
              </section>
              {newlyAdded.length > 0 && (
                <section className="collection" data-row="added" aria-labelledby="added-title">
                  <div className="section-heading">
                    <h2 id="added-title">{t("New on Orbit")}</h2>
                  </div>
                  <GameRail
                    games={newlyAdded}
                    focusedId={focusedRail === "added" ? focused.id : ""}
                    showDate={false}
                    firstCovers={firstCovers}
                    memory={rails.current.added}
                    states={collectionStates}
                    favorites={favorites}
                    open={open}
                    select={selectAdded}
                    instantScroll={consoleBrowser}
                  />
                </section>
              )}
              {/* Without release dates there is no Latest releases row, as in
                  the other versions and interfaces. */}
              {latestGames.length > 0 && (
                <section
                  className="collection"
                  data-row="latest"
                  aria-labelledby="latest-title"
                >
                  <div className="section-heading">
                    <h2 id="latest-title">{t("Latest releases")}</h2>
                  </div>
                  <GameRail
                    games={latestGames}
                    focusedId={focusedRail === "latest" ? focused.id : ""}
                    showDate={false}
                    firstCovers={newlyAdded.length ? 0 : firstCovers}
                    memory={rails.current.latest}
                    states={collectionStates}
                    favorites={favorites}
                    open={open}
                    select={selectLatest}
                    instantScroll={consoleBrowser}
                  />
                </section>
              )}
              <section
                className="collection discover-all"
                aria-labelledby="all-title"
              >
                <div className="section-heading">
                  <h2 id="all-title">{t("All games")}</h2>
                  <span>
                    {tn(discoverGames.length, "{count} game", "{count} games")}
                  </span>
                </div>
                <div className="browse-grid discover-grid" data-row="all">
                  {discoverVisible.map((g) => (
                    <GameTile
                      key={g.id}
                      game={g}
                      status={collectionStates.get(g.id)?.label}
                      favorite={favorites.has(g.id)}
                      open={open}
                      onFocus={setFocusedId}
                    />
                  ))}
                </div>
                <div ref={discoverList.end} aria-hidden="true" />
              </section>
            </>
          ) : (
            discoverEmptyNode
          )
        ) : tab === "Add-ons" || tab === "Browse" ? (
          <section className="page browse">
            <div className="page-heading">
              <h1>{t(addonsPage ? "Add-ons" : "Browse")}</h1>
              <span>
                {catalogueCount(filtered.length)}
              </span>
              {browseSearchNode}
            </div>
            {browseControlsNode}
            {browsePaginationNode}
            {filtered.length ? (
                <div
                  id="browse-results"
                  className="game-rail browse-grid"
                  data-row="browse"
                >
                  {visibleGames.map((g, index) => (
                    <GameTile
                      key={g.id}
                      game={g}
                      status={collectionStates.get(g.id)?.label}
                      favorite={favorites.has(g.id)}
                      priority={index < firstCovers}
                      open={open}
                    />
                  ))}
                </div>
            ) : (
              browseEmptyNode
            )}
          </section>
        ) : tab === "Library" ? (
          libraryNode
        ) : (
          downloadsNode
        )}
      </main>
      <footer>
        {orbit.system?.platform === "fixture" && (
          <span>{t("Local test fixture. No console connected.")}</span>
        )}
        <div className="controller-hints">
          <span>
            <b>×</b>
            {!game && tab !== "Downloads" && tab !== "Library" ? t("Open game") : t("Select")}
          </span>
          {!game && (tab === "Browse" || addonsPage) && (
            <button onClick={showSearch}>
              <b>△</b>
              {t("Search")}
            </button>
          )}
          {!game && !addonsPage && (
            <span>
              <kbd>L1</kbd>
              <kbd>R1</kbd>
              {t("Tabs")}
            </span>
          )}
          {(game || addonsPage) && (
            <button onClick={back}>
              <b>○</b>
              {t("Back")}
            </button>
          )}
        </div>
      </footer>
        </>
      )}
      {storageOpen && (
        <Modal
          title={t("Storage")}
          close={() => setStorageOpen(false)}
          className="storage-modal"
        >
          <h1>{t("Storage")}</h1>
          {storagePanel}
        </Modal>
      )}
      {orbit.system?.paired && <FreeSpaceHost drives={orbit.storage} refresh={() => orbit.refresh()} />}
      {zeroOpen && (
        <Modal title="Orbit Zero" close={() => setZeroOpen(false)} className="storage-modal orbit-zero-modal">
          {zeroPanel}
        </Modal>
      )}
      {notificationsOpen && (
        <Modal
          title={t("Notifications")}
          close={() => setNotificationsOpen(false)}
          className="storage-modal notifications-modal"
        >
          <h1>{t("Notifications")}</h1>
          {notificationsPanel}
        </Modal>
      )}
      {autoOpen && (
        <Modal title={t("App settings")} close={() => closeSettings()} className="settings-modal">
          <h1>{t("App settings")}</h1>
          {settingsNode}
        </Modal>
      )}
      {savedOpen && (
        <SavedFilters
          page={addonsPage ? "addons" : "games"}
          filters={filters}
          defaultSort={defaultSort}
          saved={orbit.savedFilters}
          sources={sourceLabels}
          change={orbit.changeSavedFilters}
          apply={(entry) => {
            replace({ ...defaultFilters, ...entry.filters, format: downloadFormats(entry.filters.format),
              addonType: entry.filters.addonType || undefined });
            setSavedOpen(false);
          }}
          close={() => setSavedOpen(false)}
        />
      )}
      {pairOpen && (
        <Pairing
          system={orbit.system}
          pair={orbit.pair}
          close={() => setPairOpen(false)}
        />
      )}
      <FavoriteNotice notice={orbit.favoriteNotice} />
    </div>
    </LibraryIcons.Provider>
  );
}
