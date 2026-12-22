// What a download is doing and what can be done with it, shared by every
// layout of Downloads (Store's list and the other interfaces' views).
import { bytes, type Game, type Job, type Storage, type System } from "./types";
import { t } from "./i18n";

const statusLabels: Record<Job["status"], string> = {
  queued: /* i18n */ "Queued",
  downloading: /* i18n */ "Downloading",
  retrying: /* i18n */ "Retrying",
  verifying: /* i18n */ "Verifying",
  "waiting-extraction": /* i18n */ "Waiting to unpack",
  inspecting: /* i18n */ "Inspecting archive",
  extracting: /* i18n */ "Extracting",
  paused: /* i18n */ "Paused",
  error: /* i18n */ "Needs attention",
  complete: /* i18n */ "Complete",
  cancelled: /* i18n */ "Cancelled",
};
export function jobStatusLabel(job: Job) {
  return t(statusLabels[job.status] || job.status);
}
export function jobStatusWithRemoval(job: Job) {
  if (job.removingFiles) return t("Deleting downloaded files…");
  return job.removalError ? t(job.removalError) : jobStatusLabel(job);
}
export function jobVerificationLabel(job: Job) {
  return job.verification === "sha256" ? t("SHA-256 verified") : t("Size verified");
}
export function jobIdentity(job: Job, game: Game | undefined) {
  const release = game?.releases.find((r) => r.id === job.releaseId);
  const title = (release && game?.title) || job.title || game?.title || job.filename;
  return { release, title };
}

export type DownloadView = "Active" | "Finished" | "Failed" | "Cancelled";
export const downloadViews: DownloadView[] = [
  /* i18n */ "Active",
  /* i18n */ "Finished",
  /* i18n */ "Failed",
  /* i18n */ "Cancelled",
];
// Time left at this speed: minutes, then hours and minutes past the first hour.
function timeLeft(speed: string, seconds: number) {
  const minutes = Math.ceil(seconds / 60);
  return minutes < 60
    ? t("{speed}/s · {minutes} min remaining", { speed, minutes })
    : t("{speed}/s · {hours} h {minutes} min remaining", { speed, hours: Math.floor(minutes / 60), minutes: minutes % 60 });
}
// A retry's wait: seconds, then minutes once it's two minutes or more.
function retryWait(seconds: number) {
  return seconds < 120 ? t("Retrying in {seconds} s", { seconds }) : t("Retrying in {minutes} min", { minutes: Math.ceil(seconds / 60) });
}
export function jobTiming(job: Job, done: number, total: number) {
  if (job.status === "retrying") {
    const seconds = Math.ceil(job.retryAt - Date.now() / 1000);
    return seconds > 0 ? retryWait(seconds) : t("Waiting to retry…");
  }
  if (job.speed > 0) return timeLeft(bytes(job.speed), (total - done) / job.speed);
}

export const inactive = (job: Job) => ["complete", "cancelled"].includes(job.status);
export const waiting = (job: Job) => ["queued", "paused", "retrying"].includes(job.status);
const runningStatuses = new Set<Job["status"]>([
  "queued", "downloading", "retrying", "verifying", "waiting-extraction", "inspecting", "extracting",
]);
export const running = (job: Job) => runningStatuses.has(job.status);

function progressPercent(done: number, total: number) {
  return total > 0 ? Math.min(100, Math.max(0, (100 * done) / total)) : 0;
}

// While extracting, progress is the extraction's.
export function progressOf(job: Job) {
  const extracting = job.status === "extracting";
  const done = extracting ? job.extracted || 0 : job.received;
  const total = extracting ? job.extractTotal || 0 : job.total;
  return { extracting, done, total, percent: progressPercent(done, total) };
}

export type DownloadSummary = ReturnType<typeof summarizeDownloads>;

export function summarizeDownloads(jobs: Job[], includeMean: boolean) {
  let count = 0, downloading = 0, received = 0, total = 0, speed = 0, percent = 0;
  for (const job of jobs) {
    if (!running(job)) continue;
    count++;
    total += job.total || 0;
    received += Math.min(job.received || 0, job.total || 0);
    if (job.status !== "downloading") continue;
    downloading++;
    speed += job.speed || 0;
    if (includeMean) percent += progressPercent(job.received, job.total);
  }
  // Shell rings count bytes across all running jobs. The Crossbar card
  // gives each downloading job equal weight, including unknown lengths.
  return {
    count, downloading, speed,
    fraction: total ? received / total : 0,
    mean: includeMean && downloading ? percent / downloading / 100 : 0,
  };
}

export type JobCommand =
  | "pause"
  | "resume"
  | "retry"
  | "cancel-dialog"
  | "password"
  | "refresh-link"
  | "replace-link"
  | "free-space"
  | "move-up"
  | "move-down"
  | "remove"
  | "packages"
  | "power";
export interface JobAction {
  command: JobCommand;
  label: string; // untranslated, for t()
  disabled: boolean;
  primary?: boolean;
}

// Paused without room to unpack: Free up space on its drive, then it resumes.
export function unpackShort(job: Job) {
  return job.status === "paused" && job.error.startsWith("Not enough free space to unpack");
}

// Store and Cinema share the list layout. Keep its history and streamed
// package exclusions separate from the Crossbar and Panorama menu policy.
export function jobActions(job: Job, {
  busy, drive, drives, queuePositions, power, list = false,
}: {
  busy: boolean;
  drive?: Storage;
  drives?: Storage[];
  queuePositions: ReadonlyMap<string, number>;
  power?: System["power"];
  list?: boolean;
}): JobAction[] {
  const actions: JobAction[] = [];
  drive ??= drives?.find(d => d.id === job.storageId);
  if (!list && job.removingFiles) busy = true;
  if (job.status === "complete" && !(list && job.streamInstall)) actions.push({ command: "packages", label: job.installation?.packages.some(p => ["ready", "error"].includes(p.state)) ? /* i18n */ "Install on PS5" : /* i18n */ "Downloaded files", disabled: busy, primary: true });
  const active = running(job);
  if (job.canEnterArchivePassword)
    actions.push({ command: "password", label: /* i18n */ "Enter archive password", disabled: busy || !drive });
  if (job.status !== "complete") {
    actions.push({
      command: active ? "pause" : job.status === "error" ? "retry" : "resume",
      label: active
        ? /* i18n */ "Pause"
        : job.status === "error"
          ? /* i18n */ "Retry download"
          : job.status === "cancelled" && !job.received
            ? /* i18n */ "Start again"
            : /* i18n */ "Resume",
      disabled: busy || (!active && !drive),
      primary: true,
    });
    actions.push({
      command: "cancel-dialog",
      label: job.status === "cancelled" ? /* i18n */ "Delete download" : /* i18n */ "Cancel",
      disabled: busy,
    });
  }
  if (unpackShort(job) && drive) actions.push({ command: "free-space", label: /* i18n */ "Free up space", disabled: busy });
  if (job.canRefreshLink) actions.push({ command: "refresh-link", label: /* i18n */ "Refresh download link", disabled: busy });
  if (job.canReplaceLink) actions.push({ command: "replace-link", label: /* i18n */ "Replace link", disabled: busy });
  if (waiting(job)) {
    const position = queuePositions.get(job.id) ?? -1;
    actions.push({ command: "move-up", label: /* i18n */ "↑ Move up", disabled: busy || position <= 0 });
    actions.push({ command: "move-down", label: /* i18n */ "↓ Move down", disabled: busy || position === queuePositions.size - 1 });
  }
  if (inactive(job) && (!list || job.status === "complete" || job.received === 0))
    actions.push({ command: "remove", label: /* i18n */ "Remove from history", disabled: busy });
  const shutdown = powerJobAction(job, power, busy);
  if (shutdown) actions.push(shutdown);
  return actions;
}

// Only receiver-managed downloads can be selected as a shutdown target.
export function powerJobAction(job: Job, power: System["power"], busy = false): JobAction | undefined {
  if (!power?.available || job.id.startsWith("zero-") || job.status === "cancelled") return;
  return { command: "power", label: power.enabled && power.jobId === job.id
    ? /* i18n */ "Cancel automatic shutdown" : /* i18n */ "Shut down when finished", disabled: busy || !!job.removingFiles };
}
