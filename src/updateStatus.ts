export interface UpdateStatus {
  available: boolean;
  updateAvailable: boolean;
  automaticCheckAfter: number;
  runningVersion: string;
  instanceId?: string;
  savedVersion: string;
  latestVersion: string;
  phase: string;
  busy: boolean;
  error: string;
  restartRequired: boolean;
  retryAt: number;
  checkedAt: number;
  checkAfter: number;
  selfRestart?: boolean;
  activationState?: "running" | "saved" | "restarting";
}
