import { useCardInsights } from "./interfaces/choice";
import type { GameInsights as Insights } from "./insights";
import { playStyleLabels, playtime } from "./insights";
import { formatNumber, t } from "./i18n";

export function MetacriticLogo({ url }: { url?: string }) {
  const logo = <img className="metacritic-logo" src="/ratings/metacritic.svg" width={40} height={40} alt={t("Metacritic")} />;
  return url ? <a href={url} target="_blank" rel="noreferrer">{logo}</a> : logo;
}

export function MetacriticScore({ score }: { score: number }) {
  const tone = score >= 75 ? "positive" : score >= 50 ? "mixed" : "negative";
  return <strong className="metacritic-score" data-tone={tone}>{formatNumber(score)}</strong>;
}

export function insightTime(minutes: number) { return t("About {hours} h", { hours: formatNumber(minutes / 60, { maximumFractionDigits: 1 }) }); }
export function InsightSummary({ insights, showMetacriticLogo }: { insights?: Insights; showMetacriticLogo: boolean }) {
  const show = useCardInsights();
  if (!show || !insights) return null;
  const minutes = playtime(insights);
  const score = insights.metacritic?.score;
  return <span className="insight-summary">
    {score != null && (
      <span className="insight-score" aria-label={t("Metacritic: {score} out of 100", { score })}>
        {showMetacriticLogo && <MetacriticLogo />}
        <MetacriticScore score={score} />
      </span>
    )}
    {minutes != null && <span>{insightTime(minutes)}</span>}
  </span>;
}
export function GameInsights({ insights, showMetacritic = true }: { insights?: Insights; showMetacritic?: boolean }) {
  if (!insights) return null;
  const h = insights.howLongToBeat, m = showMetacritic ? insights.metacritic : undefined;
  if (!h && !m) return null;
  return <section className="game-insights" aria-label={t("Reviews and playtime")}>
    {m && <p><MetacriticLogo url={m.url} /> <MetacriticScore score={m.score} />{m.platform && ` · ${m.platform.toUpperCase()}`}</p>}
    {h && <><strong>{h.url ? <a href={h.url} target="_blank" rel="noreferrer">HowLongToBeat</a> : "HowLongToBeat"}</strong><dl>
      {[h.mainMinutes,h.extrasMinutes,h.completionistMinutes].map((value,index)=>value != null && <div key={index}><dt>{t(playStyleLabels[index])}</dt><dd>{insightTime(value)}</dd></div>)}
    </dl></>}
    {h && <p className="fine">{t("Playtimes are community estimates and vary by player.")}</p>}
  </section>;
}
