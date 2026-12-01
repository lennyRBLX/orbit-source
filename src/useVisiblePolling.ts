import { useEffect } from "react";

export function useVisiblePolling(poll: () => Promise<unknown>, interval: number | null) {
  useEffect(() => {
    if (interval === null) return;
    let active = true;
    let running = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const tick = async () => {
      clearTimeout(timer);
      if (running || document.hidden) return;
      running = true;
      try {
        await poll();
      } finally {
        running = false;
        if (active && !document.hidden) timer = setTimeout(() => void tick(), interval);
      }
    };
    void tick();
    document.addEventListener("visibilitychange", tick);
    return () => {
      active = false;
      clearTimeout(timer);
      document.removeEventListener("visibilitychange", tick);
    };
  }, [poll, interval]);
}
