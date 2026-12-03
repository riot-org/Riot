import { describe, expect, it } from "vitest";

import {
  guardChipDeletes,
  handleChipKey,
  readEditor,
  trackChipSelection,
  writeEditor,
} from "./chipEditor";

const key = (k: string) => ({ key: k, altKey: false, metaKey: false, ctrlKey: false });

function caretAt(node: Node, offset: number) {
  const r = document.createRange();
  r.setStart(node, offset);
  r.collapse(true);
  const sel = window.getSelection()!;
  sel.removeAllRanges();
  sel.addRange(r);
}

describe("handleChipKey 顶墙判断", () => {
  it("原生回车包出来的 <div> 行首退格不被吞（交回浏览器删换行）", () => {
    const root = document.createElement("div");
    root.innerHTML = "分析下今天大盘<div>的分时走势</div>";
    document.body.append(root);
    caretAt(root.querySelector("div")!.firstChild!, 0);
    expect(handleChipKey(key("Backspace"), root)).toBe(false);
    root.remove();
  });

  it("编辑区真正的最前面仍然吃掉退格", () => {
    const root = document.createElement("div");
    root.innerHTML = "<div>abc</div>";
    document.body.append(root);
    caretAt(root.querySelector("div")!.firstChild!, 0);
    expect(handleChipKey(key("Backspace"), root)).toBe(true);
    root.remove();
  });

  it("行尾 Delete 不被当成顶墙", () => {
    const root = document.createElement("div");
    root.innerHTML = "<div>abc</div><div>def</div>";
    document.body.append(root);
    caretAt(root.querySelector("div")!.firstChild!, 3);
    expect(handleChipKey(key("Delete"), root)).toBe(false);
    root.remove();
  });
});

describe("guardChipDeletes 选区删除", () => {
  it("全选后退格连块带字整段删掉", () => {
    const root = document.createElement("div");
    root.contentEditable = "true";
    document.body.append(root);
    writeEditor(root, [
      { kind: "cmd", value: "create-plugin" },
      { kind: "text", value: " 创建" },
    ]);
    const r = document.createRange();
    r.selectNodeContents(root);
    const sel = window.getSelection()!;
    sel.removeAllRanges();
    sel.addRange(r);
    let changed = 0;
    const off = guardChipDeletes(root, () => false, () => changed++);
    const e = new InputEvent("beforeinput", {
      inputType: "deleteContentBackward",
      cancelable: true,
    });
    // jsdom 不给目标区间；WebKit 给的就是整个选区。
    Object.defineProperty(e, "getTargetRanges", { value: () => [r.cloneRange()] });
    root.dispatchEvent(e);
    expect(e.defaultPrevented).toBe(true);
    expect(readEditor(root)).toEqual([]);
    expect(changed).toBe(1);
    off();
    root.remove();
  });

  /** 派一次带目标区间的退格（jsdom 不给 getTargetRanges，WebKit 给的就是选区）。 */
  function backspace(root: HTMLElement, r: Range) {
    const e = new InputEvent("beforeinput", {
      inputType: "deleteContentBackward",
      cancelable: true,
    });
    Object.defineProperty(e, "getTargetRanges", { value: () => [r.cloneRange()] });
    root.dispatchEvent(e);
    return e;
  }

  function editor(segs: Parameters<typeof writeEditor>[1]) {
    const root = document.createElement("div");
    root.contentEditable = "true";
    document.body.append(root);
    writeEditor(root, segs);
    return root;
  }

  function select(startNode: Node, startOffset: number, endNode: Node, endOffset: number) {
    const r = document.createRange();
    r.setStart(startNode, startOffset);
    r.setEnd(endNode, endOffset);
    const sel = window.getSelection()!;
    sel.removeAllRanges();
    sel.addRange(r);
    return r;
  }

  it("只选中块后面的文字（块没选上）也自己删，光标留在块后面", () => {
    const root = editor([
      { kind: "ref", value: "a.py" },
      { kind: "text", value: " 111" },
    ]);
    const text = root.lastChild!;
    const r = select(text, 0, text, 4);
    const off = guardChipDeletes(root, () => false, () => {});
    // 交给原生删的话，WebKit 把光标甩到块左边。
    expect(backspace(root, r).defaultPrevented).toBe(true);
    expect(readEditor(root)).toEqual([{ kind: "ref", value: "a.py" }]);
    const sel = window.getSelection()!;
    expect(sel.isCollapsed).toBe(true);
    // 落点是块后面那个守卫节点，在守卫字符之后。
    expect(sel.anchorNode).toBe(root.lastChild);
    expect(sel.anchorNode?.previousSibling).toBe(root.querySelector("[data-chip]"));
    expect(sel.anchorOffset).toBe(1);
    off();
    root.remove();
  });

  it("全选删除后光标落在一个存在的位置上", () => {
    const root = editor([
      { kind: "ref", value: "a.py" },
      { kind: "text", value: " 111" },
    ]);
    // WebKit 全选给的区间：起点在句首守卫节点里，不在 root 层。
    const r = select(root.firstChild!, 0, root.lastChild!, 4);
    const off = guardChipDeletes(root, () => false, () => {});
    backspace(root, r);
    expect(root.childNodes.length).toBe(0);
    const sel = window.getSelection()!;
    expect(sel.anchorNode).toBe(root);
    expect(sel.anchorOffset).toBe(0);
    off();
    root.remove();
  });

  it("不贴块的选区仍交给原生删", () => {
    const root = editor([
      { kind: "ref", value: "a.py" },
      { kind: "text", value: " 111 222" },
    ]);
    const text = root.lastChild!;
    const r = select(text, 5, text, 8);
    const off = guardChipDeletes(root, () => false, () => {});
    expect(backspace(root, r).defaultPrevented).toBe(false);
    off();
    root.remove();
  });
});

describe("trackChipSelection", () => {
  it("选区盖住的块标上 data-selected，没盖住的不标", () => {
    const root = document.createElement("div");
    root.contentEditable = "true";
    document.body.append(root);
    writeEditor(root, [
      { kind: "ref", value: "a.py" },
      { kind: "text", value: " 111" },
    ]);
    const chip = root.querySelector<HTMLElement>("[data-chip]")!;
    const sel = window.getSelection()!;
    const off = trackChipSelection(root);
    const pick = (start: Node, so: number, end: Node, eo: number) => {
      const r = document.createRange();
      r.setStart(start, so);
      r.setEnd(end, eo);
      sel.removeAllRanges();
      sel.addRange(r);
      document.dispatchEvent(new Event("selectionchange"));
    };

    pick(root.firstChild!, 0, root.lastChild!, 4);
    expect(chip.hasAttribute("data-selected")).toBe(true);
    // 只选了块后面的字。
    pick(root.lastChild!, 0, root.lastChild!, 4);
    expect(chip.hasAttribute("data-selected")).toBe(false);
    off();
    root.remove();
  });
});
