import { useEffect, useState } from "react";
import { api, ApiError } from "./api";
import { Modal } from "./components";
import type { System } from "./types";
import { t } from "./i18n";

export function Pairing({
  system,
  pair,
  close,
  inline = false,
}: {
  system: System | null;
  pair: (code: string) => Promise<void>;
  close: () => void;
  // In a settings page instead of a dialog (Crossbar, Cinema, Panorama).
  inline?: boolean;
}) {
  const local = !!system?.localSessionAvailable;
  const lan = !!system?.localNetworkAccess;
  const networkAccessSupported = system?.localNetworkAccess !== undefined;
  const [code, setCode] = useState(""),
    [consoleCode, setConsoleCode] = useState(""),
    [consoleAddress, setConsoleAddress] = useState(""),
    [error, setError] = useState(""),
    [notice, setNotice] = useState(""),
    [pairing, setPairing] = useState(false),
    [showing, setShowing] = useState(false),
    [retryAt, setRetryAt] = useState(0),
    [remaining, setRemaining] = useState(0);
  useEffect(() => {
    if (!local) return;
    let alive = true;
    // Fetch on every opening, including after a payload restart; do not reuse a cached code.
    void api<{ pairCode: string; address: string }>("/session").then(
      (session) => {
        if (alive) {
          setConsoleCode(session.pairCode);
          setConsoleAddress(session.address);
        }
      },
      (e: Error) => {
        if (alive) setError(e.message);
      },
    );
    return () => {
      alive = false;
    };
  }, [local]);
  useEffect(() => {
    if (!retryAt) return;
    const update = () =>
      setRemaining(Math.max(0, Math.ceil((retryAt - Date.now()) / 1000)));
    update();
    const timer = setInterval(update, 1000);
    return () => clearInterval(timer);
  }, [retryAt]);
  function cooldown(seconds: number) {
    setRemaining(seconds);
    setRetryAt(Date.now() + seconds * 1000);
  }
  async function showCode() {
    setShowing(true);
    setError("");
    setNotice("");
    try {
      const result = await api<{ retryAfter: number }>("/pair/show", {});
      cooldown(result.retryAfter);
      setNotice(
        t("Code shown on your PS5. You can show it again when the timer ends."),
      );
    } catch (e) {
      if (e instanceof ApiError && e.retryAfter) cooldown(e.retryAfter);
      setError((e as Error).message);
    } finally {
      setShowing(false);
    }
  }
  async function submit() {
    setPairing(true);
    setError("");
    try {
      await pair(code);
      close();
    } catch (e) {
      setError((e as Error).message);
    } finally {
      setPairing(false);
    }
  }
  const title = lan || (local && networkAccessSupported)
    ? t("Server address")
    : local || system?.paired
      ? t("Pair another device")
      : t("Pair with your PS5");
  const address = local && consoleAddress
    ? `http://${consoleAddress}:${location.port || "80"}/`
    : lan ? `${location.origin}/` : "";
  const networkAddress = address && (
    <p>
      {t("Open Orbit directly on this console or your local network.")}
      <br />
      <bdi>{address}</bdi>
    </p>
  );
  const body = (
    <>
      <h1>{title}</h1>
      {lan ? (
        networkAddress
      ) : local ? (
        <>
          {networkAccessSupported
            ? networkAddress
            : <p>{t("Open Orbit on your phone or computer and enter this code.")}</p>}
          <div className="pairing-code persistent-code" role="status">
            <span>{networkAccessSupported && "Orbit Zero · "}{t("Pairing code")}</span>
            <strong
              aria-label={
                consoleCode
                  ? t("Pairing code {code}", {
                      code: consoleCode.split("").join(" "),
                    })
                  : undefined
              }
            >
              {consoleCode || t("Loading…")}
            </strong>
            <p>
              {t(
                "This stays on screen until you close it. The code changes when Orbit restarts.",
              )}
            </p>
          </div>
          <div className="dialog-actions">
            <button className="primary" data-initial-focus onClick={close}>
              {t("Done")}
            </button>
          </div>
        </>
      ) : (
        <>
          <p>
            {system?.paired
              ? t(
                  "Open this Orbit address on the new device, then enter the code shown on your PS5.",
                )
              : t("Enter the six-digit code shown in Orbit on your PS5.")}
          </p>
          <div className="pairing-help">
            <p>
              {t("On this PS5")} · {t("App settings")} → {t("Devices")}
            </p>
            {system?.pairNotificationAvailable && (
              <button
                type="button"
                disabled={showing || remaining > 0}
                onClick={() => {
                  void showCode();
                }}
              >
                {showing
                  ? t("Showing code…")
                  : remaining > 0
                    ? t("Show again in {seconds} s", { seconds: remaining })
                    : t("Show code on PS5")}
              </button>
            )}
            {notice && (
              <p className="pairing-notice" role="status">
                {notice}
              </p>
            )}
          </div>
          {!system?.paired && (
            <form
              onSubmit={(e) => {
                e.preventDefault();
                void submit();
              }}
            >
              <label className="field">
                {t("Pairing code")}
                <input
                  className="code-input"
                  data-initial-focus
                  inputMode="numeric"
                  autoComplete="one-time-code"
                  pattern="[0-9]{6}"
                  maxLength={6}
                  value={code}
                  onChange={(e) => setCode(e.target.value.replace(/\D/g, ""))}
                  required
                />
              </label>
              <div className="dialog-actions">
                <button
                  className="primary"
                  disabled={code.length !== 6 || pairing}
                >
                  {pairing ? t("Pairing…") : t("Pair device")}
                </button>
              </div>
            </form>
          )}
        </>
      )}
      {error && (
        <p className="form-error" role="alert">
          {error}
        </p>
      )}
    </>
  );
  return inline ? (
    <section className="pairing-panel" aria-label={title}>
      {body}
    </section>
  ) : (
    <Modal title={title} close={close} className="pairing-modal">
      {body}
    </Modal>
  );
}
