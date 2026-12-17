import { afterEach, describe, expect, it, vi } from "vitest";
import { fireEvent, renderHook } from "@testing-library/react";
import { isTyping, useWaitingKeys, type WaitingKeyActions } from "./useWaitingKeys";

function setup() {
  const a: WaitingKeyActions = {
    forward: vi.fn(),
    back: vi.fn(),
    review: vi.fn(),
    choose: vi.fn(),
    answer: vi.fn(),
    skip: vi.fn(),
    escape: vi.fn(),
  };
  const pane = document.createElement("section");
  pane.tabIndex = -1;
  document.body.appendChild(pane);
  const view = renderHook(() => useWaitingKeys(a, { current: pane }));
  return { a, pane, view };
}

afterEach(() => {
  document.body.innerHTML = "";
});

describe("useWaitingKeys", () => {
  it("K goes forward and J goes back", () => {
    const { a } = setup();
    fireEvent.keyDown(window, { key: "k" });
    fireEvent.keyDown(window, { key: "j" });
    expect(a.forward).toHaveBeenCalledTimes(1);
    expect(a.back).toHaveBeenCalledTimes(1);
  });

  it("A and D choose 0 and 1, and a held key (repeat) acts once", () => {
    const { a } = setup();
    fireEvent.keyDown(window, { key: "a" });
    fireEvent.keyDown(window, { key: "a", repeat: true });
    fireEvent.keyDown(window, { key: "d" });
    fireEvent.keyDown(window, { key: "d", repeat: true });
    expect((a.choose as ReturnType<typeof vi.fn>).mock.calls).toEqual([[0], [1]]);
  });

  it("S skips once per press; a repeat is ignored", () => {
    const { a } = setup();
    fireEvent.keyDown(window, { key: "s" });
    fireEvent.keyDown(window, { key: "s", repeat: true });
    expect(a.skip).toHaveBeenCalledTimes(1);
  });

  it("R asks to answer; Shift+R and V start the review instead", () => {
    const { a } = setup();
    fireEvent.keyDown(window, { key: "r" });
    expect(a.answer).toHaveBeenCalledTimes(1);
    expect(a.review).not.toHaveBeenCalled();
    fireEvent.keyDown(window, { key: "R", shiftKey: true });
    fireEvent.keyDown(window, { key: "v" });
    expect(a.review).toHaveBeenCalledTimes(2);
    expect(a.answer).toHaveBeenCalledTimes(1);
  });

  it("Esc escapes", () => {
    const { a } = setup();
    fireEvent.keyDown(window, { key: "Escape" });
    expect(a.escape).toHaveBeenCalledTimes(1);
  });

  it("Ctrl, Cmd and Alt chords do nothing", () => {
    const { a } = setup();
    for (const mod of [{ ctrlKey: true }, { metaKey: true }, { altKey: true }]) {
      for (const key of ["k", "j", "a", "d", "r", "s", "v", "Escape"]) fireEvent.keyDown(window, { key, ...mod });
    }
    for (const fn of Object.values(a)) expect(fn).not.toHaveBeenCalled();
  });

  it("does nothing while typing in a field", () => {
    const { a } = setup();
    for (const tag of ["textarea", "input", "select"]) {
      const el = document.createElement(tag);
      document.body.appendChild(el);
      for (const key of ["k", "j", "a", "d", "r", "s", "v", "Escape"]) fireEvent.keyDown(el, { key });
    }
    for (const fn of Object.values(a)) expect(fn).not.toHaveBeenCalled();
  });

  it("ArrowDown and ArrowUp walk the list outside the pane but not inside it", () => {
    const { a, pane } = setup();
    fireEvent.keyDown(window, { key: "ArrowDown" });
    fireEvent.keyDown(window, { key: "ArrowUp" });
    expect(a.forward).toHaveBeenCalledTimes(1);
    expect(a.back).toHaveBeenCalledTimes(1);
    const inner = document.createElement("button");
    pane.appendChild(inner);
    fireEvent.keyDown(inner, { key: "ArrowDown" });
    fireEvent.keyDown(inner, { key: "ArrowUp" });
    expect(a.forward).toHaveBeenCalledTimes(1);
    expect(a.back).toHaveBeenCalledTimes(1);
  });

  it("Enter on a list row focuses the pane; Enter elsewhere does not", () => {
    const { pane } = setup();
    const list = document.createElement("div");
    list.className = "wp-list";
    const row = document.createElement("div");
    row.className = "wp-row";
    row.tabIndex = 0;
    list.appendChild(row);
    document.body.appendChild(list);
    fireEvent.keyDown(document.body, { key: "Enter" });
    expect(document.activeElement).not.toBe(pane);
    fireEvent.keyDown(row, { key: "Enter" });
    expect(document.activeElement).toBe(pane);
  });

  it("stops listening when unmounted", () => {
    const { a, view } = setup();
    view.unmount();
    fireEvent.keyDown(window, { key: "k" });
    expect(a.forward).not.toHaveBeenCalled();
  });
});

describe("isTyping", () => {
  it("is true for fields and editable content, false otherwise", () => {
    expect(isTyping(document.createElement("textarea"))).toBe(true);
    expect(isTyping(document.createElement("input"))).toBe(true);
    expect(isTyping(document.createElement("button"))).toBe(false);
    expect(isTyping(null)).toBe(false);
  });
});
