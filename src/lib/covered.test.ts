import { afterEach, describe, expect, it, vi } from "vitest";

import { isCovered } from "./covered";

const rect = (x: number, y: number, w: number, h: number) => new DOMRect(x, y, w, h);

describe("isCovered", () => {
  const box = document.createElement("div");
  const inner = box.appendChild(document.createElement("p"));
  const page = document.createElement("div");
  const hit = (fn: (x: number, y: number) => Element | null) => {
    document.elementFromPoint = vi.fn(fn);
  };
  afterEach(() => {
    Reflect.deleteProperty(document, "elementFromPoint");
  });

  it("is covered when another page lies over all of it", () => {
    hit(() => page);
    expect(isCovered(box, rect(0, 0, 400, 400))).toBe(true);
  });

  it("is not covered when only part of it is", () => {
    hit((_x, y) => (y < 300 ? page : inner));
    expect(isCovered(box, rect(0, 0, 400, 400))).toBe(false);
  });

  it("only looks at the part inside the window", () => {
    hit((x, y) => (x >= 0 && y >= 0 ? inner : null));
    expect(isCovered(box, rect(-300, -300, 400, 400))).toBe(false);
    expect(isCovered(box, rect(-500, 0, 400, 400))).toBe(true);
  });
});
