import { t } from "../i18n";
import { Select } from "../Select";
import { setInterfacePrefs, useInterfacePrefs } from "./choice";

export function Appearance({ page = false }: { page?: boolean }) {
  const { prefs } = useInterfacePrefs();
  const scores = t("Scores and playtimes on game cards");
  const motionLabel = t("Motion");

  if (page) {
    return (
      <section className="appearance-page" aria-labelledby="appearance-title">
        <h1 className="settings-title" id="appearance-title">{t("Appearance")}</h1>
        <div className="appearance-rows">
          <div className="appearance-row">
            <span className="appearance-row-text"><strong>{t("Interface")}</strong></span>
            <span>{t("Store")}</span>
          </div>
          <div className="appearance-row">
            <span className="appearance-row-text"><strong>{motionLabel}</strong></span>
            <Select
              label={motionLabel}
              value={prefs.motion}
              options={[{ value: "full", label: t("Full") }, { value: "reduced", label: t("Reduced") }]}
              onChange={(value) => setInterfacePrefs({ motion: value === "reduced" ? "reduced" : "full" })}
            />
          </div>
          <div className="appearance-row">
            <span className="appearance-row-text"><strong>{scores}</strong></span>
            <Select
              label={scores}
              value={prefs.cardInsights ? "on" : "off"}
              options={[{ value: "on", label: t("On") }, { value: "off", label: t("Off") }]}
              onChange={(value) => setInterfacePrefs({ cardInsights: value === "on" })}
            />
          </div>
        </div>
      </section>
    );
  }

  return (
    <section className="storage-row appearance-settings" aria-labelledby="appearance-title">
      <strong id="appearance-title">{t("Appearance")}</strong>
      <div className="appearance-option">
        <span>{t("Interface")}</span>
        <strong>{t("Store")}</strong>
      </div>
      <div className="appearance-options">
        <div className="appearance-option" role="radiogroup" aria-label={scores}>
          <span>{scores}</span>
          {[true, false].map((on) => (
            <button
              key={String(on)}
              role="radio"
              aria-checked={prefs.cardInsights === on}
              aria-pressed={prefs.cardInsights === on}
              onClick={() => setInterfacePrefs({ cardInsights: on })}
            >
              {on ? t("On") : t("Off")}
            </button>
          ))}
        </div>
        <div className="appearance-option" role="radiogroup" aria-label={motionLabel}>
          <span>{motionLabel}</span>
          {(["full", "reduced"] as const).map((motion) => (
            <button
              key={motion}
              role="radio"
              aria-checked={prefs.motion === motion}
              aria-pressed={prefs.motion === motion}
              onClick={() => setInterfacePrefs({ motion })}
            >
              {motion === "full" ? t("Full") : t("Reduced")}
            </button>
          ))}
        </div>
      </div>
    </section>
  );
}
