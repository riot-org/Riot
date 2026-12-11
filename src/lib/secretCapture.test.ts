import { describe, expect, it } from "vitest";

import { capturedSecretName } from "./secretCapture";

describe("capturedSecretName", () => {
  it("认出取值结果里的名字", () => {
    expect(
      capturedSecretName("已存为 ${env:SITE_SID}（会话内临时保存，184 字）。值没有给你"),
    ).toBe("SITE_SID");
    expect(capturedSecretName("状态 200。已存为 ${env:API_TOKEN}（会话内临时保存，40 字）。")).toBe(
      "API_TOKEN",
    );
  });

  it("别的结果不认", () => {
    expect(capturedSecretName(undefined)).toBeNull();
    expect(capturedSecretName("已在 #p 输入 \"${env:SITE_PASS}\"")).toBeNull();
  });
});
