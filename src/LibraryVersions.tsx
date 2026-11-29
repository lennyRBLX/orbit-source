import { useState } from "react";
import { Select } from "./Select";
import { placeName, t } from "./i18n";
import type { LibraryGame, Storage } from "./types";
import type { LibraryModel } from "./useLibrary";

export function ReplacementProgress({ model }: { model: LibraryModel }) {
  const [error, setError] = useState("");
  const plan = model.snapshot?.replacement;
  if (!plan) return null;
  return <section className="notice" aria-live="polite">
    <strong>{plan.title} · {plan.from} → {plan.target}</strong>
    <p className="library-path">{plan.path}</p>
    <p>{plan.phase === "removal" ? (plan.native
      ? t("Delete the selected game from the PS5 home screen, then return to Library.")
      : t("Checking removal before starting the replacement.")) : plan.phase === "verify"
      ? t("Verifying the installed version and source.") : plan.phase === "install"
      ? t("Installation") : t("Follow the replacement in Downloads.")}</p>
    {plan.error && <p role="alert">{t(plan.error)}</p>}
    {plan.phase === "removal" && model.snapshot?.action?.action === "replace-version" &&
      model.snapshot.action.state === "error" && <p role="alert">{t(model.snapshot.action.message)}</p>}
    {(plan.phase === "removal" || plan.phase === "removed" || plan.status === "cancelled") && <button disabled={model.working} onClick={() => {
      setError("");
      void model.run("cancel-replacement", { jobId: plan.id }).catch(e => setError(e.message));
    }}>{t("Cancel")}</button>}
    {error && <p role="alert">{error}</p>}
  </section>;
}

export function VersionActions({ game, model, drives }: { game: LibraryGame; model: LibraryModel; drives: Storage[] }) {
  const [selected, setSelected] = useState("");
  const [destination, setDestination] = useState("");
  const [request, setRequest] = useState("");
  const [error, setError] = useState("");
  const options = game.versions || [];
  if (!options.length || model.snapshot?.replacement) return null;
  const option = options.find(v => v.releaseId === selected);
  const latest = options.find(v => v.version === game.availableVersion);
  const drive = drives.find(d => d.id === destination) || drives.find(d => game.path.startsWith(d.path + "/")) || drives[0];
  const action = model.snapshot?.action;
  const checked = !!option && !!drive && action?.action === "preview-version" && action.id === request &&
    action.state === "complete" && action.sourceKey === game.sourceKey && action.releaseId === selected &&
    action.storageId === drive.id && !!action.identity;
  const disabled = model.stale || model.working || !game.onDrive;
  async function submit() {
    if (!drive || !option) return;
    setError("");
    try {
      const id = await model.run(checked ? "replace-version" : "preview-version", {
        sourceKey: game.sourceKey, titleId: game.titleId, releaseId: selected,
        storageId: drive.id, from: game.version, target: option.version,
        ...(checked ? { confirmed: true, previewId: action?.id, identity: action?.identity } : {}),
      });
      setRequest(id);
    } catch (e) { setError((e as Error).message); }
  }
  function choose(id: string) { setSelected(id); setRequest(""); setError(""); }
  return <section className="library-confirm">
    {latest && <p><strong>{t("Update available")}</strong> · {game.version} → {game.availableVersion}</p>}
    {!option ? <div className="dialog-actions">
      {latest && <button disabled={disabled} onClick={() => choose(latest.releaseId)}>{t("Update")}</button>}
      <button disabled={disabled} onClick={() => choose(options[0].releaseId)}>{t("Choose version")}</button>
    </div> : <>
      <Select label={t("Choose version")} value={selected} onChange={choose}
        options={options.map(v => ({ value: v.releaseId, label: `${v.version} · ${v.format} · ${v.provider}` }))} />
      <p><bdi>{game.title}</bdi> · {game.titleId} · {game.version} → {option.version}</p>
      <p className="library-path">{game.path}</p>
      <Select label={t("Destination")} value={drive?.id || ""} onChange={id => { setRequest(""); setDestination(id); }}
        options={drives.map(d => ({ value: d.id, label: `${placeName(d.label)} · ${d.path}` }))} />
      {checked && <p>{t("Confirm removal of this copy and installation of the selected version.")}</p>}
      <div className="dialog-actions">
        <button disabled={disabled || !drive} onClick={() => void submit()}>{checked ? t("Confirm replacement") : t("Check replacement")}</button>
        <button onClick={() => choose("")}>{t("Cancel")}</button>
      </div>
      {error && <p role="alert">{error}</p>}
    </>}
  </section>;
}
