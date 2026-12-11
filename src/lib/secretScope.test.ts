import { describe, expect, it } from "vitest";

import { isUnbounded, normalizeScopeInput, validScopeEntry } from "./secretScope";

describe("secretScope", () => {
  it("和 Rust 的 valid_scope_entry 同一套规则", () => {
    for (const ok of ["*", "process", "web:a.com", "web:*.a.com", "file:/x", "file:*", "mcp:gh"]) {
      expect(validScopeEntry(ok)).toBe(true);
    }
    for (const bad of ["", "web:", "web:a com", "web:.a.com", "file:rel/x", "mcp:", "ftp:x"]) {
      expect(validScopeEntry(bad)).toBe(false);
    }
  });

  it("手输的域名和网址整理成网站条目", () => {
    expect(normalizeScopeInput("App.A.com")).toBe("web:app.a.com");
    expect(normalizeScopeInput("https://x.a.com:8443/login?y")).toBe("web:x.a.com");
    expect(normalizeScopeInput("*.a.com")).toBe("web:*.a.com");
    expect(normalizeScopeInput("process")).toBe("process");
    expect(normalizeScopeInput("file:/Users/me/app")).toBe("file:/Users/me/app");
    expect(normalizeScopeInput("a com")).toBeNull();
    expect(normalizeScopeInput("  ")).toBeNull();
  });

  it("空范围和带 * 的都算不限", () => {
    expect(isUnbounded([])).toBe(true);
    expect(isUnbounded(undefined)).toBe(true);
    expect(isUnbounded(["web:a.com", "*"])).toBe(true);
    expect(isUnbounded(["web:a.com"])).toBe(false);
  });
});
