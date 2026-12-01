/* Defer artwork outside the loading area even on browsers without native
 * lazy loading. The PS5 also releases distant covers after a long scroll. */
const watched = new Map<Element, (visible: boolean) => void>();
const geometry = new Map<Element, (rect: DOMRect) => void>();
const defaultMargin = 180;
const tileMargin = 520;
let observer: IntersectionObserver | undefined;
let listening = false;
let frame = 0;

function cleanup() {
  if (!watched.size) {
    observer?.disconnect();
    observer = undefined;
  }
  if (geometry.size) return;
  if (listening) {
    window.removeEventListener("scroll", schedule, true);
    window.removeEventListener("resize", schedule);
    listening = false;
  }
  cancelAnimationFrame(frame);
  frame = 0;
}
function checkVisible() {
  frame = 0;
  // Read tile geometry even when a horizontal rail clips the next few cards.
  const positions = [...geometry].map(([element, check]) => ({ rect: element.getBoundingClientRect(), check }));
  positions.forEach(({ rect, check }) => check(rect));
}
function schedule() {
  if (!frame) frame = requestAnimationFrame(checkVisible);
}
export function watchArtwork(
  element: Element, load: (visible: boolean) => void,
  { retainOffscreen, boundRetention, initiallyVisible }: {
    retainOffscreen: boolean;
    boundRetention: boolean;
    initiallyVisible: boolean;
  },
) {
  let previous: boolean | undefined = initiallyVisible || undefined;
  const report = (visible: boolean) => {
    if (retainOffscreen && !boundRetention && !visible) return;
    if (visible !== previous) {
      previous = visible;
      load(visible);
    }
  };
  if (!retainOffscreen && typeof IntersectionObserver !== "undefined") {
    watched.set(element, report);
    observer ||= new IntersectionObserver(
      (entries) => entries.forEach((entry) => watched.get(entry.target)?.(entry.isIntersecting)),
      { rootMargin: `${defaultMargin}px` },
    );
    observer.observe(element);
  } else {
    geometry.set(element, (rect) => {
      // A catalogue tucked behind Details keeps the covers it already has.
      if (boundRetention && (!rect.width || !rect.height)) return;
      const margin = retainOffscreen ? tileMargin : defaultMargin;
      const horizontal = boundRetention && previous ? Math.max(margin, window.innerWidth * 2) : margin;
      const vertical = boundRetention && previous ? Math.max(margin, window.innerHeight * 2) : margin;
      report(rect.width > 0 && rect.height > 0 &&
        rect.bottom > -vertical && rect.top < window.innerHeight + vertical &&
        rect.right > -horizontal && rect.left < window.innerWidth + horizontal);
    });
    if (!listening) {
      window.addEventListener("scroll", schedule, {
        capture: true,
        passive: true,
      });
      window.addEventListener("resize", schedule, { passive: true });
      listening = true;
    }
    schedule();
  }
  return () => {
    if (watched.delete(element)) observer?.unobserve(element);
    geometry.delete(element);
    cleanup();
  };
}
