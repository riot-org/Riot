import { describe, expect, it } from "vitest";

import { advanceCuts, newCuts } from "./liveCode";

const lines = (n: number, f: (i: number) => string) => Array.from({ length: n }, (_, i) => `${f(i)}\n`).join("");

describe("advanceCuts", () => {
  it("freezes finished lines and never changes what it froze", () => {
    const code = lines(200, (i) => `const a${i} = ${i};`);
    let cuts = newCuts("ts");
    for (let n = 1; n <= code.length; n += 11) {
      const next = advanceCuts(cuts, "ts", code.slice(0, n));
      expect(next.frozen.slice(0, cuts.frozen.length)).toEqual(cuts.frozen);
      expect(code.startsWith(next.frozen.join(""))).toBe(true);
      cuts = next;
    }
    expect(cuts.frozen.length).toBeGreaterThanOrEqual(3);
  });

  it("does not cut inside a block comment", () => {
    const code = `/*\n${lines(150, (i) => `x ${i}`)}`;
    expect(advanceCuts(newCuts("ts"), "ts", code).frozen).toEqual([]);
  });

  it("starts over when the text is replaced", () => {
    const cuts = advanceCuts(newCuts("ts"), "ts", lines(100, (i) => `a${i};`));
    expect(cuts.frozen.length).toBeGreaterThan(0);
    expect(advanceCuts(cuts, "ts", "b;\n").frozen).toEqual([]);
  });
});
