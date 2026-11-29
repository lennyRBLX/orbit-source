import type { Game, Job, LibraryGame, Release, Storage } from "./types";
import { gamePlatform } from "./platform";

export function downloadSpacePlan(
  release: Release,
  drive: Storage,
  jobs: Job[],
) {
  const planned = jobs.some(
    (job) =>
      job.releaseId === release.id &&
      job.storageId === drive.id &&
      job.status !== "complete" &&
      job.status !== "cancelled",
  );
  // Download again starts from zero. A cancelled record is not reusable data:
  // its file may have been deleted manually or belong to a disconnected drive.
  // Only the download: Orbit checks for room to unpack an archive just before
  // unpacking it, so games can be queued before that room exists.
  const after = drive.projectedFreeBytes - (planned ? 0 : release.sizeBytes);
  return { planned, after, enough: after >= 16 * 1024 ** 2 };
}

// Where a new download of this option goes unless the user picks a drive: the
// drive already downloading it, the console's preferred drive while it has
// room, then the drive with the most room left. When none has room, the
// preferred drive, then the first external.
export function defaultDrive(
  drives: Storage[],
  preferred: string | undefined,
  release: Release,
  jobs: Job[],
) {
  let best: Storage | undefined, room = 0;
  const plans = drives.map((drive) => downloadSpacePlan(release, drive, jobs));
  const queued = drives.find((_, i) => plans[i].planned);
  if (queued) return queued;
  for (const [i, drive] of drives.entries()) {
    const plan = plans[i];
    if (!plan.enough) continue;
    if (drive.id === preferred) return drive;
    if (!best || plan.after > room) { best = drive; room = plan.after; }
  }
  return best || drives.find((d) => d.id === preferred) || drives.find((d) => d.external) || drives[0];
}

export interface CollectionState {
  // English, marked for the catalogue; translated where it is shown.
  label: string;
  kind: "download" | "library" | "related";
  job?: Job;
  libraryGame?: LibraryGame;
}
const rank: Record<Job["status"], number> = {
  downloading: 0,
  verifying: 1,
  "waiting-extraction": 1,
  inspecting: 1,
  extracting: 1,
  queued: 2,
  retrying: 3,
  paused: 4,
  error: 5,
  complete: 6,
  cancelled: 7,
};
const labels: Record<Job["status"], string> = {
  downloading: /* i18n */ "Downloading",
  verifying: /* i18n */ "Verifying",
  "waiting-extraction": /* i18n */ "Waiting to unpack",
  inspecting: /* i18n */ "Inspecting archive",
  extracting: /* i18n */ "Extracting",
  queued: /* i18n */ "Queued",
  retrying: /* i18n */ "Retrying",
  paused: /* i18n */ "Paused",
  error: /* i18n */ "Needs attention",
  complete: /* i18n */ "Downloaded",
  cancelled: /* i18n */ "Cancelled",
};
export function releaseState(
  release: Release,
  jobs: Job[],
  games: LibraryGame[],
): CollectionState | undefined {
  // A page option has a stable ID before its filename and format are known.
  const pageOption = release.sourceId === "remote" && !release.filename;
  // Identify direct options by their file as well as their catalogue ID.
  let job: Job | undefined;
  for (const candidate of jobs) {
    if (candidate.status === "cancelled" || candidate.releaseId !== release.id) continue;
    // A PSPKG option ID already identifies the provider choice as queued.
    const matchesFile = candidate.titleId === release.titleId &&
        (pageOption || (candidate.format === release.format && candidate.filename === release.filename)) &&
        (candidate.total === release.sizeBytes || (release.sourceId === "remote" && !release.sizeBytes));
    if ((release.pspkgListingId || matchesFile) && (!job || rank[candidate.status] < rank[job.status])) job = candidate;
  }
  if (job && job.status !== "complete")
    return { label: labels[job.status], kind: "download", job };
  const baseGame = !release.addonId && (!release.pspkgContentKind || release.pspkgContentKind === "game");
  const candidates = (baseGame ? games : []).filter(
    (g) =>
      g.titleId === release.titleId &&
      g.platform === gamePlatform(release) &&
      (g.onDrive || g.installed),
  );
  // Library doesn't carry a trustworthy installed version. Do not suppress a versioned
  // option on the strength of its title ID, a display name or an old download record.
  const exact = candidates.find(
    (g) =>
      g.onDrive &&
      g.format === release.format &&
      !release.version &&
      g.path.split("/").pop() === release.filename &&
      (g.sizeBytes === null || g.sizeBytes === release.sizeBytes),
  );
  if (exact)
    return {
      label: /* i18n */ "In Library",
      kind: "library",
      libraryGame: exact,
    };
  if (job) return { label: /* i18n */ "Downloaded", kind: "download", job };
  if (candidates.length)
    return {
      label: /* i18n */ "Related copy in Library",
      kind: "related",
      libraryGame: candidates[0],
    };
}
// A copy of the game installed on the PS5 or on one of its drives, as Library
// lists it: the same title ID and platform as one of its options. Add-ons don't count.
export function installedGameIds(catalogue: Game[], library: LibraryGame[]): Set<string> {
  const titles = { ps4: new Set<string>(), ps5: new Set<string>() };
  for (const entry of library) {
    if ((entry.platform === "ps4" || entry.platform === "ps5") && (entry.onDrive || entry.installed))
      titles[entry.platform].add(entry.titleId);
  }
  const installed = new Set<string>();
  if (!titles.ps4.size && !titles.ps5.size) return installed;
  for (const game of catalogue) {
    if (game.releases.some((r) => !r.addonId && (r.titleIds ?? [r.titleId]).some(id => titles[gamePlatform(r)].has(id))))
      installed.add(game.id);
  }
  return installed;
}
export function groupById<T>(items: readonly T[], id: (item: T) => string): Map<string, T[]> {
  const groups = new Map<string, T[]>();
  for (const item of items) {
    const key = id(item);
    const group = groups.get(key);
    if (group) group.push(item);
    else groups.set(key, [item]);
  }
  return groups;
}

export function gameState(
  game: Game,
  jobsByRelease: ReadonlyMap<string, Job[]>,
  libraryByTitle: ReadonlyMap<string, LibraryGame[]>,
): CollectionState | undefined {
  let best: CollectionState | undefined;
  for (const release of game.releases) {
    const state = releaseState(release, jobsByRelease.get(release.id) || [], libraryByTitle.get(release.titleId) || []);
    if (!state) continue;
    if (state.job && state.job.status !== "complete") return state;
    if (!best || (state.kind === "library" && best.kind !== "library") ||
        (state.kind === "download" && best.kind === "related")) best = state;
  }
  return best;
}
