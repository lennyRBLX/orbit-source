import { useEffect, useSyncExternalStore } from "react";

export type InterfaceName = "store" | "crossbar" | "cinema" | "panorama";

interface InterfacePrefs {
  name: InterfaceName;
  motion: "full" | "reduced";
  cardInsights: boolean;
}

type AppearanceOptions = Omit<InterfacePrefs, "name">;

const storageKey = "orbit.interface.v1";
const defaults: InterfacePrefs = {
  name: "store",
  motion: "full",
  cardInsights: true,
};

function read(): InterfacePrefs {
  try {
    const saved = JSON.parse(
      localStorage.getItem(storageKey) || "{}",
    ) as Partial<AppearanceOptions>;
    return {
      // Keep the supported preferences from older themes and always load Store.
      name: defaults.name,
      motion: saved.motion === "reduced" ? "reduced" : "full",
      cardInsights: saved.cardInsights !== false,
    };
  } catch {
    return defaults;
  }
}

let prefs = read();
const listeners = new Set<() => void>();

export function setInterfacePrefs(next: Partial<AppearanceOptions>) {
  prefs = { ...prefs, ...next };
  try {
    localStorage.setItem(storageKey, JSON.stringify(prefs));
  } catch {
    // Private browsing or a full store: the settings last for this visit.
  }
  for (const listener of listeners) listener();
}

function subscribe(notify: () => void) {
  listeners.add(notify);
  return () => { listeners.delete(notify); };
}

const cardInsightsSnapshot = () => prefs.cardInsights;
export function useCardInsights() {
  return useSyncExternalStore(subscribe, cardInsightsSnapshot);
}

const prefsSnapshot = () => prefs;
export function useInterfacePrefs() {
  const current = useSyncExternalStore(subscribe, prefsSnapshot);
  useEffect(() => {
    const root = document.documentElement;
    root.dataset.interface = current.name;
    root.dataset.motion = current.motion;
  }, [current.name, current.motion]);
  return { prefs: current };
}
