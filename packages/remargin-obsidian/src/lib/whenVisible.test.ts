/** Tests for deferring work until an element is visible. */

import { strict as assert } from "node:assert";
import { afterEach, beforeEach, describe, it, mock } from "node:test";
import { SETTLE_MS, whenVisible } from "./whenVisible.ts";

const el = {} as Element;
const root = {} as Element;

/** Starts `whenVisible` on a fake observer the test drives by hand. */
function start() {
  const seen = { observed: [] as Element[], root: undefined as unknown, disconnects: 0, runs: 0 };
  let notify: ((visible: boolean) => void) | undefined;
  class FakeObserver {
    constructor(
      callback: (entries: { isIntersecting: boolean }[]) => void,
      options: IntersectionObserverInit
    ) {
      seen.root = options.root;
      notify = (visible) => callback([{ isIntersecting: visible }]);
    }
    observe(target: Element) {
      seen.observed.push(target);
    }
    disconnect() {
      seen.disconnects += 1;
    }
  }
  const cancel = whenVisible(
    el,
    root,
    () => {
      seen.runs += 1;
    },
    FakeObserver as unknown as typeof IntersectionObserver
  );
  return { seen, cancel, notify: (visible: boolean) => notify?.(visible) };
}

describe("whenVisible", () => {
  beforeEach(() => mock.timers.enable({ apis: ["setTimeout"] }));
  afterEach(() => mock.timers.reset());

  it("watches the element inside the given root", () => {
    const { seen } = start();
    assert.deepEqual(seen.observed, [el]);
    assert.equal(seen.root, root);
  });

  it("does not run while the element is out of view", () => {
    const { seen, notify } = start();
    notify(false);
    mock.timers.tick(SETTLE_MS);
    assert.equal(seen.runs, 0);
    assert.equal(seen.disconnects, 0);
  });

  it("runs at once and stops watching when the element starts in view", () => {
    const { seen, notify } = start();
    notify(true);
    assert.equal(seen.runs, 1);
    assert.equal(seen.disconnects, 1);
  });

  it("runs once when the element is scrolled into view and stays", () => {
    const { seen, notify } = start();
    notify(false);
    notify(true);
    assert.equal(seen.runs, 0);
    mock.timers.tick(SETTLE_MS);
    assert.equal(seen.runs, 1);
    assert.equal(seen.disconnects, 1);
  });

  it("does not run when the element is only scrolled past", () => {
    const { seen, notify } = start();
    notify(false);
    notify(true);
    notify(false);
    mock.timers.tick(SETTLE_MS);
    assert.equal(seen.runs, 0);
  });

  it("does not run after it is cancelled", () => {
    const { seen, cancel, notify } = start();
    notify(false);
    notify(true);
    cancel();
    mock.timers.tick(SETTLE_MS);
    assert.equal(seen.runs, 0);
    assert.equal(seen.disconnects, 1);
  });
});
