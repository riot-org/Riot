import { describe, expect, it } from "vitest";

import { hostOf, isPrivateHost } from "./widgetFetch";

describe("isPrivateHost", () => {
  it("本机和内网拦下", () => {
    for (const h of ["localhost", "api.localhost", "printer.local", "127.0.0.1", "10.1.2.3", "172.20.0.1", "192.168.1.1", "169.254.169.254", "100.100.1.1", "0.0.0.0", "[::1]", "fe80::1", "fd00::2", "::ffff:127.0.0.1", "224.0.0.1", "240.1.2.3", "[64:ff9b::7f00:1]", "::7f00:1", "ff02::1"]) {
      expect(isPrivateHost(h), h).toBe(true);
    }
  });
  it("公网放行", () => {
    for (const h of ["push2.eastmoney.com", "qt.gtimg.cn", "8.8.8.8", "172.32.0.1", "198.18.0.5", "198.20.0.1", "2606:4700::1111"]) {
      expect(isPrivateHost(h), h).toBe(false);
    }
  });
});

describe("hostOf", () => {
  it("只认 http(s)", () => {
    expect(hostOf("https://Qt.GTimg.cn/q=sh600519")).toBe("qt.gtimg.cn");
    expect(hostOf("ftp://x.com/")).toBeNull();
    expect(hostOf("not a url")).toBeNull();
  });
});
