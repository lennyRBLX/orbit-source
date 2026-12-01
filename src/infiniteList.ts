import { useCallback, useEffect, useRef, useState } from "react";

// Mount the next tiles while the end of the list is still this far below the
// viewport, so neither scrolling nor controller focus reaches an empty edge.
const AHEAD = 1600;

/* Long grids append tiles in batches. A new `reset` value (such as a
 * changed filter) starts again from the first step. */
export function useInfiniteList(
  total: number, step: number, reset: unknown = null,
  viewport?: string, sideways = false, ahead = AHEAD,
) {
  const [shown, setShown] = useState({ reset, count: step });
  if (shown.reset !== reset) setShown({ reset, count: step });
  const count = shown.reset === reset ? shown.count : step;
  const visible = Math.min(total, count);
  const end = useRef<HTMLDivElement>(null);
  const more = useCallback(() => {
    if (visible < total)
      setShown((current) => current.reset === reset && current.count === count
        ? { reset, count: count + step } : current);
  }, [count, reset, step, total, visible]);
  useEffect(() => {
    if (visible >= total) return;
    let frame = 0;
    // Scroll geometry also works in older console browsers.
    const check = () => {
      frame = 0;
      if (viewport) {
        const box = document.querySelector<HTMLElement>(viewport);
        if (!box?.getClientRects().length) return;
        if (sideways
          ? box.scrollWidth - Math.abs(box.scrollLeft) - box.clientWidth <= AHEAD
          : box.scrollHeight - box.scrollTop - box.clientHeight <= 600) more();
        return;
      }
      const element = end.current;
      if (!element?.getClientRects().length) return;
      if (element.getBoundingClientRect().top < window.innerHeight + ahead) more();
    };
    const schedule = () => {
      if (!frame) frame = requestAnimationFrame(check);
    };
    window.addEventListener("scroll", schedule, { capture: true, passive: true });
    window.addEventListener("resize", schedule, { passive: true });
    schedule();
    return () => {
      cancelAnimationFrame(frame);
      window.removeEventListener("scroll", schedule, { capture: true });
      window.removeEventListener("resize", schedule);
    };
  }, [viewport, sideways, ahead, visible, total, more]);
  return { visible, end, more };
}
