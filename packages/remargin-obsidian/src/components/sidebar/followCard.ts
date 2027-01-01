/** Keeps a focused card in place while the cards around it render and change height. */

/** How long scrolling and height changes must pause before the card is released, in milliseconds. */
export const QUIET_MS = 1000;

/** User input that means the user has taken over the scroll. */
const TAKEOVER_EVENTS = ["wheel", "pointerdown", "touchstart", "keydown"] as const;

/**
 * Calls `scrollToCard` each time the content of `viewport` changes height, until scrolling and
 * height changes pause for `QUIET_MS` or the user takes over. Returns the function that stops it.
 */
export function followCard(
  viewport: HTMLElement,
  scrollToCard: () => void,
  Observer: typeof ResizeObserver = ResizeObserver
): () => void {
  // The scrollbar is a sibling of the viewport, so input is watched on their parent.
  const area = viewport.parentElement ?? viewport;
  const observer = new Observer(() => {
    stayActive();
    scrollToCard();
  });
  const stop = () => {
    clearTimeout(timer);
    observer.disconnect();
    viewport.removeEventListener("scroll", stayActive);
    for (const name of TAKEOVER_EVENTS) area.removeEventListener(name, stop);
  };
  const stayActive = () => {
    clearTimeout(timer);
    timer = setTimeout(stop, QUIET_MS);
  };
  let timer = setTimeout(stop, QUIET_MS);
  viewport.addEventListener("scroll", stayActive, { passive: true });
  for (const name of TAKEOVER_EVENTS) area.addEventListener(name, stop, { passive: true });
  if (viewport.firstElementChild) observer.observe(viewport.firstElementChild);
  return stop;
}
