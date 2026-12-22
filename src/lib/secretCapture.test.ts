import { describe, expect, it } from "vitest";

import { capturedSecretNames } from "./secretCapture";

describe("capturedSecretNames", () => {
  it("认出取值结果里的名字", () => {
    expect(
      capturedSecretNames("已存为 ${env:SITE_SID}（会话内临时保存，184 字）。值没有给你"),
    ).toEqual(["SITE_SID"]);
    expect(capturedSecretNames("状态 200。已存为 ${env:API_TOKEN}（会话内临时保存，40 字）。")).toEqual([
      "API_TOKEN",
    ]);
  });

  it("别的结果不认", () => {
    expect(capturedSecretNames(undefined)).toEqual([]);
    expect(capturedSecretNames("已在 #p 输入 \"${env:SITE_PASS}\"")).toEqual([]);
  });

  it("一次存了多个：全认出来，按顺序", () => {
    const r =
      "已存为 ${env:GH_SID}（会话内临时保存，40 字）。值没有给你\n\n" +
      "已存为 ${env:GH_LOGGED_IN}（会话内临时保存，3 字）。值没有给你";
    expect(capturedSecretNames(r)).toEqual(["GH_SID", "GH_LOGGED_IN"]);
  });
});
