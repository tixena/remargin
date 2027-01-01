/** Defers work on an element until the user scrolls to it. */

/** How far outside the visible part an element already counts as visible. */
const NEARBY = "200px";

/** How long an element scrolled into view must stay there, in milliseconds. */
export const SETTLE_MS = 100;

/**
 * Runs `onVisible` once, when `el` is near the visible part of `root`: at once when it starts
 * there, or after it stays for `SETTLE_MS`, so a long scroll skips what it only passes. Returns
 * the function that cancels it.
 */
export function whenVisible(
  el: Element,
  root: Element,
  onVisible: () => void,
  Observer: typeof IntersectionObserver = IntersectionObserver
): () => void {
  let started = false;
  let timer: ReturnType<typeof setTimeout> | undefined;
  const run = () => {
    observer.disconnect();
    onVisible();
  };
  const observer = new Observer(
    (entries) => {
      const visible = entries[entries.length - 1]?.isIntersecting ?? false;
      clearTimeout(timer);
      if (visible && !started) run();
      else if (visible) timer = setTimeout(run, SETTLE_MS);
      started = true;
    },
    { root, rootMargin: NEARBY }
  );
  observer.observe(el);
  return () => {
    clearTimeout(timer);
    observer.disconnect();
  };
}
