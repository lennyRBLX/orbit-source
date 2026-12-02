import { useEffect, useRef, useState } from "react";
import { api } from "./api";
import type { UpdateStatus as Status } from "./updateStatus";
import { t } from "./i18n";
import { rich } from "./Rich";
import {
  readRestart,
  rememberRestart,
  checkRestart,
  clearRestart,
  restartStorage,
} from "./restartVerification";
export function Updates({ onStopped }: { onStopped: () => void }) {
  const [restart, setRestart] = useState(() => readRestart(restartStorage()));
  const [status, setStatus] = useState<Status | null>(null);
  const [error, setError] = useState("");
  const [sending, setSending] = useState(false);
  const [confirmStop, setConfirmStop] = useState(false);
  const [confirmRestart, setConfirmRestart] = useState(false);
  const [stopped, setStopped] = useState(false);
  // Orbit restarting itself: its port closes for a few seconds, then a new session answers.
  const [restarting, setRestarting] = useState(false);
  const restartingRef = useRef(false);
  restartingRef.current = restarting || status?.phase === "restarting";
  const [restartSince, setRestartSince] = useState(0);
  useEffect(() => setRestartSince(restarting ? Date.now() : 0), [restarting]);
  const [now, setNow] = useState(Date.now());
  useEffect(() => {
    if (stopped) return;
    let active = true;
    let loading = false;
    const refresh = async () => {
      if (loading) return;
      loading = true;
      try {
        const next = await api<Status>("/updates");
        if (active) {
          setStatus(next);
          setError("");
          if (next.phase !== "restarting") setRestarting(false);
        }
      } catch (e) {
        if (active && !restartingRef.current) setError((e as Error).message);
        else if (active) setRestarting(true);
      } finally {
        loading = false;
      }
    };
    void refresh();
    const timer = setInterval(() => {
      setNow(Date.now());
      void refresh();
    }, 2000);
    return () => {
      active = false;
      clearInterval(timer);
    };
  }, [stopped]);
  async function act(action: "check" | "stop" | "restart") {
    setSending(true);
    setError("");
    try {
      const next = await api<Status>("/updates", {
        action,
        ...(action === "check" ? {} : { confirmed: true }),
      });
      setStatus(next);
      if (action === "stop") {
        setRestart(rememberRestart(next, restartStorage()));
        setStopped(true);
        onStopped();
      }
      if (action === "restart") {
        setRestart(rememberRestart(next, restartStorage()));
        setRestarting(true);
        setConfirmRestart(false);
      }
    } catch (e) {
      setError((e as Error).message);
    } finally {
      setSending(false);
    }
  }
  const restartResult =
    restart &&
    status &&
    !stopped &&
    !restarting &&
    !(status.instanceId === restart.instance && status.phase === "restarting")
      ? checkRestart(restart, status)
      : null;
  const disabled = sending || status?.busy;
  const checkWait = Math.max(0, Math.ceil(
    Math.max(status?.retryAt || 0, status?.checkAfter || 0) - now / 1000,
  ));
  return (
    <section className="updates-panel" aria-labelledby="updates-title">
      <h2 id="updates-title">{t("Orbit update")}</h2>
      {restarting && !stopped ? (
        <div className="notice" role="status">
          <strong>{t("Restarting Orbit…")}</strong>
          <p>
            {t(
              "Downloads pause while Orbit restarts, then continue. This page reconnects by itself.",
            )}
          </p>
          {restartSince > 0 && now - restartSince > 60000 && (
            <p>
              {rich(
                "Orbit hasn’t answered yet. If it doesn’t come back, run {path} from your payload manager.",
                {
                  path: <b>/data/orbit-store/orbit_store.elf</b>,
                },
              )}
            </p>
          )}
        </div>
      ) : stopped ? (
        <div className="notice" role="status">
          <strong>{t("Orbit is stopping.")}</strong>
          <p>
            {rich(
              "Open your payload manager and run {path} once, or use a copy you opted to keep in sync. Then reopen the Orbit icon or reconnect here. Resume your downloads when you’re ready.",
              { path: <b>/data/orbit-store/orbit_store.elf</b> },
            )}
          </p>
          <button onClick={() => location.reload()}>
            {t("Reconnect to Orbit")}
          </button>
        </div>
      ) : !status ? (
        <p>{t("Loading installed version…")}</p>
      ) : (
        <>
          <dl className="update-versions">
            <div>
              <dt>{t("Running")}</dt>
              <dd>{status.runningVersion}</dd>
            </div>
            <div>
              <dt>{t("Saved for next start")}</dt>
              <dd>{status.savedVersion || t("Not recorded yet")}</dd>
            </div>
            {status.latestVersion && (
              <div>
                <dt>{t("Latest release")}</dt>
                <dd>
                  <a href="https://github.com/lennyRBLX/orbit-store-ps5/releases/latest" target="_blank" rel="noreferrer">
                    {status.latestVersion} · GitHub
                  </a>
                </dd>
              </div>
            )}
          </dl>
          {restartResult && (
            <div className="notice" role="status">
              <p>
                {restartResult === "verified"
                  ? t("Orbit {version} restarted successfully.", {
                      version: status.runningVersion,
                    })
                  : restartResult === "wrong-version"
                    ? t(
                        "Orbit {running} is running, but {expected} was selected. Start the saved payload from /data/orbit-store/orbit_store.elf.",
                        {
                          running: status.runningVersion,
                          expected: restart!.version,
                        },
                      )
                    : restartResult === "previous"
                      ? t(
                          "The previous Orbit session is still running. Wait for it to stop, then start the saved payload.",
                        )
                      : t(
                          "The running version matches, but this older service cannot confirm a new session.",
                        )}
              </p>
              <button
                onClick={() => {
                  clearRestart(restartStorage());
                  setRestart(null);
                }}
              >
                {t("Dismiss")}
              </button>
            </div>
          )}
          {!status.available ? (
            <p className="notice">
              {t(
                "Updates are available from Orbit running on your PS5.",
              )}
            </p>
          ) : (
            <>
              {status.updateAvailable && (
                <p className="notice" role="status">
                  {t("Orbit {version} is available", { version: status.latestVersion })}
                </p>
              )}
              <div className="dialog-actions">
                <button disabled={disabled || checkWait > 0} onClick={() => void act("check")}>
                  {status.phase === "checking"
                    ? t("Checking…")
                    : checkWait > 0
                      ? t("Check again in {seconds} s", { seconds: checkWait })
                      : t("Check for updates")}
                </button>
              </div>
              {status.selfRestart &&
                !confirmStop &&
                (!confirmRestart ? (
                  <button
                    className={status.restartRequired ? "primary" : undefined}
                    disabled={disabled}
                    onClick={() => setConfirmRestart(true)}
                  >
                    {t("Restart Orbit")}
                  </button>
                ) : (
                  <div className="notice">
                    <p>
                      {t(
                        "Restart Orbit now? Active downloads pause and continue once Orbit is back.",
                      )}
                    </p>
                    <div className="dialog-actions">
                      <button
                        className="primary"
                        disabled={disabled}
                        onClick={() => void act("restart")}
                      >
                        {t("Restart now")}
                      </button>
                      <button
                        disabled={disabled}
                        onClick={() => setConfirmRestart(false)}
                      >
                        {t("Keep running")}
                      </button>
                    </div>
                  </div>
                ))}
              {confirmRestart ? null : !confirmStop ? (
                <button
                  disabled={disabled}
                  onClick={() => setConfirmStop(true)}
                >
                  {t("Stop Orbit to restart")}
                </button>
              ) : (
                <div className="notice">
                  <p>
                    {rich(
                      "Stop Orbit and pause active downloads? Then run {path} (or a synced copy) from your payload manager and reopen Orbit. Other payloads keep running.",
                      { path: <b>/data/orbit-store/orbit_store.elf</b> },
                    )}
                  </p>
                  <div className="dialog-actions">
                    <button
                      disabled={disabled}
                      onClick={() => void act("stop")}
                    >
                      {t("Stop Orbit")}
                    </button>
                    <button
                      disabled={disabled}
                      onClick={() => setConfirmStop(false)}
                    >
                      {t("Keep running")}
                    </button>
                  </div>
                </div>
              )}
            </>
          )}
          {status.error && (
            <p className="form-error" role="alert">
              {t(status.error)}
            </p>
          )}
        </>
      )}
      {error && (
        <p className="form-error" role="alert">
          {error}
        </p>
      )}
    </section>
  );
}
