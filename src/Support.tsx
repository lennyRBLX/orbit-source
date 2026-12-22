import { useEffect, useMemo, useState } from "react";
import { shareSnapshot } from "./snapshot";
import { api } from "./api";
import { t } from "./i18n";
import { Modal, Icon } from "./components";
import fallback from "./support-default.json" with { type: "json" };
import "./support.css";

export function SupportPanel() {
  const [links, setLinks] = useState(fallback.links);
  const [selected, select] = useState(fallback.links[0].url);
  const [showQR, setShowQR] = useState(false);
  useEffect(() => {
    const controller = new AbortController();
    let timer: ReturnType<typeof setTimeout> | undefined;
    let pending = true;
    let loading = false;
    const refresh = async () => {
      clearTimeout(timer);
      if (!pending || loading || controller.signal.aborted || document.hidden) return;
      loading = true;
      try {
        const value = await api<typeof fallback & { refreshing?: boolean }>("/support", undefined, {
          signal: controller.signal,
        });
        if (controller.signal.aborted) return;
        if (Array.isArray(value.links) && value.links.length) {
          setLinks(previous => shareSnapshot(previous, value.links));
        }
        pending = value.refreshing === true;
        if (pending && !document.hidden) timer = setTimeout(refresh, 1_000);
      } catch {
        // Keep the last usable links when the service is unavailable.
        pending = false;
      } finally {
        loading = false;
      }
    };
    document.addEventListener("visibilitychange", refresh);
    void refresh();
    return () => {
      controller.abort();
      clearTimeout(timer);
      document.removeEventListener("visibilitychange", refresh);
    };
  }, []);
  const current = links.find(link => link.url === selected) || links[0];
  const size = current.qr?.length ?? 0;
  const path = useMemo(() => {
    const commands: string[] = [];
    current.qr?.forEach((row, y) => {
      for (let x = 0; x < row.length; x++) {
        if (row[x] === "1") commands.push(`M${x+4} ${y+4}h1v1h-1z`);
      }
    });
    return commands.join("");
  }, [current.qr]);
  return <section className="orbit-support" aria-label={t("Support Orbit")}>
    <h2>{t("Support Orbit")}</h2>
    <p className="support-lead">{t("Orbit stays free.")}</p>
    <p>{t("If Orbit is useful to you, you can help cover the costs of AI tools, test consoles, hardware and servers.")}</p>
    <p className="support-optional">{t("Support is entirely optional.")}</p>
    {links.length > 1 && <div className="support-providers" role="group" aria-label={t("Support options")}>
      {links.map(link => <button key={link.url} type="button" aria-pressed={current.url === link.url} onClick={() => select(link.url)}>
        {link.label}
      </button>)}
    </div>}
    <div className="support-destination">
      <strong>{current.label}</strong><span className="support-url">{current.url.replace(/^https:\/\//, "")}</span>
    </div>
    <div className="support-actions">
      <a href={current.url} className="primary support-open" target="_blank" rel="noopener noreferrer">{t("Open support page")} ↗</a>
      {size > 0 && <button type="button" aria-expanded={showQR} onClick={() => setShowQR(value => !value)}>{showQR ? t("Hide QR code") : t("Show QR code")}</button>}
    </div>
    {showQR && size > 0 && <figure className="support-qr">
      <svg viewBox={`0 0 ${size+8} ${size+8}`} role="img" aria-label={t("Scan with your phone")} shapeRendering="crispEdges">
        <rect width={size+8} height={size+8} fill="white"/><path d={path} fill="black"/>
      </svg>
      <figcaption>{t("Scan with your phone")}</figcaption>
    </figure>}
  </section>;
}
export function SupportEntry() {
  const [open, setOpen] = useState(false);
  return <>
    <button className="support-entry" type="button" aria-haspopup="dialog" onClick={() => setOpen(true)}>
      <Icon name="heart"/><span><strong>{t("Support Orbit")}</strong><small>{t("Optional support for development")}</small></span><span aria-hidden="true">›</span>
    </button>
    {open && <div data-support-dialog><Modal title={t("Support Orbit")} close={() => setOpen(false)}><SupportPanel/></Modal></div>}
  </>;
}
