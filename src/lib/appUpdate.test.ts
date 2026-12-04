import { describe, expect, it } from "vitest";

import { IDLE, type InstallState, downloadPercent, updateAction } from "./appUpdate";

const newer = { newer: true, canInstall: true };

describe("updateAction", () => {
  it("没有新版本时什么都不给", () => {
    expect(updateAction(null, IDLE)).toBe("none");
    expect(updateAction({ newer: false, canInstall: true }, IDLE)).toBe("none");
  });

  it("能应用内安装就给下载，不能就去浏览器下", () => {
    expect(updateAction(newer, IDLE)).toBe("download");
    // 网页版、dev 构建：宿主说装不了。
    expect(updateAction({ newer: true, canInstall: false }, IDLE)).toBe("external");
  });

  it("按下载 → 就绪 → 安装的顺序走", () => {
    expect(updateAction(newer, { phase: "downloading" })).toBe("downloading");
    expect(updateAction(newer, { phase: "ready", version: "0.2.0" })).toBe("restart");
    expect(updateAction(newer, { phase: "installing", version: "0.2.0" })).toBe("installing");
  });

  it("失败后退回手动下载，不再给应用内的入口", () => {
    const failed: InstallState = { phase: "failed", error: "x" };
    expect(updateAction(newer, failed)).toBe("external");
  });

  it("下好的那份不受之后查询结果的影响", () => {
    // 下好之后再点一次「检查更新」，查询失败（info 还是旧值）或被限流回了
    // 「没有新版」，都不能把「重启并安装」收走 —— 包已经在宿主手里了。
    const ready: InstallState = { phase: "ready", version: "0.2.0" };
    expect(updateAction(null, ready)).toBe("restart");
    expect(updateAction({ newer: false, canInstall: true }, ready)).toBe("restart");
    expect(updateAction(null, { phase: "downloading" })).toBe("downloading");
  });
});

describe("downloadPercent", () => {
  it("不知道总大小就不给百分比", () => {
    expect(downloadPercent(1024, null)).toBeNull();
    expect(downloadPercent(1024, 0)).toBeNull();
  });

  it("向下取整", () => {
    expect(downloadPercent(0, 200)).toBe(0);
    expect(downloadPercent(1, 200)).toBe(0);
    expect(downloadPercent(99, 200)).toBe(49);
    expect(downloadPercent(100, 200)).toBe(50);
  });

  it("没收完之前不显示 100", () => {
    expect(downloadPercent(199, 200)).toBe(99);
    expect(downloadPercent(1_999_999, 2_000_000)).toBe(99);
    expect(downloadPercent(200, 200)).toBe(100);
    // 响应头报小了（压缩传输时会有），收的比总数还多：算收完。
    expect(downloadPercent(250, 200)).toBe(100);
  });
});
