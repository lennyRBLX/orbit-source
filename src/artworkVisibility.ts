/* Defer artwork outside the loading area even on browsers without native
 * lazy loading. Catalogue tiles stop observing once they start loading. */
const watched = new Map<Element, (visible: boolean) => void>();
const geometry = new Map<Element, { load: (visible: boolean) => void; margin: number }>();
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
  const visibility = [...geometry].map(([element, { load, margin }]) => {
    const rect = element.getBoundingClientRect();
    const visible =
      rect.width > 0 &&
      rect.height > 0 &&
      rect.bottom > -margin &&
      rect.top < window.innerHeight + margin &&
      rect.right > -margin &&
      rect.left < window.innerWidth + margin;
    return { load, visible };
  });
  visibility.forEach(({ load, visible }) => load(visible));
}
function schedule() {
  if (!frame) frame = requestAnimationFrame(checkVisible);
}
export function watchArtwork(element: Element, load: (visible: boolean) => void, retainOffscreen = false) {
  let previous: boolean | undefined;
  const report = (visible: boolean) => {
    if (retainOffscreen && !visible) return;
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
    geometry.set(element, { load: report, margin: retainOffscreen ? tileMargin : defaultMargin });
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
