import { useEffect, useState } from "react";
import { useUpdates } from "./updateStatus";
import { t } from "./i18n";

const dismissedKey = "orbit.dismissed-update.v1";
export function UpdateNotice({
  enabled,
  hidden,
  onViewUpdate,
  onAvailable,
}: {
  enabled: boolean;
  hidden: boolean;
  onViewUpdate: () => void;
  // Crossbar, Cinema and Panorama mark Settings while an update is available.
  onAvailable?: (available: boolean) => void;
}) {
  const { status } = useUpdates(enabled && "notice");
  const available = enabled && !!status?.updateAvailable;
  useEffect(() => onAvailable?.(available), [available, onAvailable]);
  const [dismissed, setDismissed] = useState(() => {
    try {
      return sessionStorage.getItem(dismissedKey) || "";
    } catch {
      return "";
    }
  });
  if (
    !enabled ||
    hidden ||
    !status?.updateAvailable ||
    status.latestVersion === dismissed
  )
    return null;
  return (
    <aside
      className="update-notice"
      aria-label={t("Orbit update")}
      role="status"
    >
      <div>
        <strong>
          {t("Orbit {version} is available", { version: status.latestVersion })}
        </strong>
      </div>
      <div className="update-notice-actions">
        <button onClick={onViewUpdate}>{t("View update")}</button>
        <button
          aria-label={t("Dismiss update notification")}
          onClick={() => {
            setDismissed(status.latestVersion);
            try {
              sessionStorage.setItem(dismissedKey, status.latestVersion);
            } catch {
              /* This view still dismisses. */
            }
          }}
        >
          {t("Not now")}
        </button>
      </div>
    </aside>
  );
}
