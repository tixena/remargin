/** Tests for holding a focused card in place while the layout settles. */

import { strict as assert } from "node:assert";
import { afterEach, beforeEach, describe, it, mock } from "node:test";
import { followCard, QUIET_MS } from "./followCard.ts";

/** Starts `followCard` on a fake viewport whose height changes the test drives by hand. */
function start() {
  const seen = { scrolls: 0, connected: false };
  let resize: (() => void) | undefined;
  class FakeObserver {
    constructor(callback: () => void) {
      resize = () => {
        if (seen.connected) callback();
      };
    }
    observe() {
      seen.connected = true;
    }
    disconnect() {
      seen.connected = false;
    }
  }
  const area = new EventTarget();
  const viewport = Object.assign(new EventTarget(), { firstElementChild: {}, parentElement: area });
  const stop = followCard(
    viewport as unknown as HTMLElement,
    () => {
      seen.scrolls += 1;
    },
    FakeObserver as unknown as typeof ResizeObserver
  );
  return { seen, stop, viewport, area, resize: () => resize?.() };
}

describe("followCard", () => {
  beforeEach(() => mock.timers.enable({ apis: ["setTimeout"] }));
  afterEach(() => mock.timers.reset());

  it("scrolls to the card again on every height change", () => {
    const { seen, resize } = start();
    resize();
    mock.timers.tick(QUIET_MS - 1);
    resize();
    mock.timers.tick(QUIET_MS - 1);
    resize();
    assert.equal(seen.scrolls, 3);
  });

  it("releases the card once the layout is quiet", () => {
    const { seen, resize } = start();
    resize();
    mock.timers.tick(QUIET_MS);
    resize();
    assert.equal(seen.scrolls, 1);
  });

  it("keeps the card while a long scroll is still moving", () => {
    const { seen, resize, viewport } = start();
    mock.timers.tick(QUIET_MS - 1);
    viewport.dispatchEvent(new Event("scroll"));
    mock.timers.tick(QUIET_MS - 1);
    resize();
    assert.equal(seen.scrolls, 1);
  });

  for (const input of ["wheel", "pointerdown", "touchstart", "keydown"]) {
    it(`releases the card on ${input}`, () => {
      const { seen, resize, area } = start();
      area.dispatchEvent(new Event(input));
      resize();
      assert.equal(seen.scrolls, 0);
    });
  }

  it("releases the card when stopped", () => {
    const { seen, resize, stop } = start();
    stop();
    resize();
    assert.equal(seen.scrolls, 0);
  });
});
